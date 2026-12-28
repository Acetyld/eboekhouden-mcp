//! The source side of the approval service `akkoord` (its CONTRACT.md is the agreement):
//! `akkoord` shows the user one card with every change on it and carries out what they said yes to.
//!
//! - `akkoord_voorbeeld` prepares one change and tells what it would do. It has a reading path of its own: it
//!   calls the reading half of a write tool (`plan_...`), which holds a `Lezer` that cannot write, and never the
//!   tool, `approve` or `Plan::doen`. So it changes nothing at any `Level`, `Auto` included. Behind that,
//!   stand.rs refuses at the door every request that is not a known read.
//! - `akkoord_uitvoeren` carries out exactly that change, with the proof of the user's yes (bewijs.rs): it prepares
//!   the change again from what e-Boekhouden has now, and stops when the fingerprint differs from the one the user
//!   approved.
//!
//! What a card holds is in no log and on no disk: neither tool writes to the request log. Only a change that is
//! carried out gets its record in the history of approvals, as every change does.

mod bewijs;
mod kaart;

#[cfg(test)]
pub(super) mod tests;

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use super::inrichting::{optional, read_bool, read_f64, read_u64};
use super::lezer::Wijziging;
use super::*;
use crate::stand::{Afloop, Lezing, Stand};

pub(crate) use bewijs::Sleutel;

/// How long `akkoord_uitvoeren` works on its answer at most: `akkoord` stops listening after 240 seconds.
const UITVOEREN_MAX: Duration = if cfg!(test) {
    Duration::from_secs(4)
} else {
    Duration::from_secs(230)
};
/// How much of that the checks before the change may take. Later than this nothing is started any more, so the
/// change itself has time to give its outcome.
const VOORBEREIDEN_MAX: Duration = if cfg!(test) {
    Duration::from_secs(2)
} else {
    Duration::from_secs(110)
};

/// `akkoord` on this server: its key, and one change at a time.
pub struct Akkoord {
    sleutel: Sleutel,
    beurt: Arc<tokio::sync::Mutex<()>>,
}

impl Akkoord {
    pub fn new(sleutel: Sleutel) -> Self {
        Self {
            sleutel,
            beurt: Arc::default(),
        }
    }
}

/// The tools this module adds, which exist only with a key.
pub(super) const TOOLS: [&str; 2] = ["akkoord_voorbeeld", "akkoord_uitvoeren"];

/// The changes that go on a card of their own although they are no `Kind::Heavy`: one call reaches many
/// customers, or moves money in bulk.
const INGRIJPEND: [&str; 3] = [
    "betaalbestand_maken",
    "facturen_mailen",
    "incassobestand_maken",
];

/// The write tools by name, with their reading half.
macro_rules! acties {
    ($($naam:ident => $plan:ident),* $(,)?) => {
        const ACTIES: &[&str] = &[$(stringify!($naam)),*];

        async fn plan_van(
            actie: &str,
            lezer: Lezer,
            run: Arc<Run>,
            gegevens: Value,
        ) -> Result<Plan, Halt> {
            $(
                if actie == stringify!($naam) {
                    // Boxed: the plans together would make one very large future.
                    return Box::pin(gelezen(EbMcp::$plan, lezer, run, gegevens)).await;
                }
            )*
            Err(Halt::Error(format!("Er is geen wijziging {actie:?} in EB MCP.")))
        }
    };
}

/// Reads the arguments the way the tool itself takes them, and makes the plan.
async fn gelezen<A, F, Fut>(
    plan: F,
    lezer: Lezer,
    run: Arc<Run>,
    gegevens: Value,
) -> Result<Plan, Halt>
where
    A: serde::de::DeserializeOwned,
    F: FnOnce(Lezer, Arc<Run>, A) -> Fut,
    Fut: Future<Output = Result<Plan, Halt>>,
{
    let args = serde_json::from_value(gegevens)
        .map_err(|e| Halt::Error(format!("De gegevens kloppen niet: {e}")))?;
    plan(lezer, run, args).await
}

acties! {
        aanmaning_versturen => plan_aanmaning_versturen,
        abonnement_toevoegen => plan_abonnement_toevoegen,
        abonnement_verwijderen => plan_abonnement_verwijderen,
        abonnement_wijzigen => plan_abonnement_wijzigen,
        abonnementen_factureren => plan_abonnementen_factureren,
        activiteit_toevoegen => plan_activiteit_toevoegen,
        activiteit_verwijderen => plan_activiteit_verwijderen,
        activiteit_wijzigen => plan_activiteit_wijzigen,
        afschrift_inlezen => plan_afschrift_inlezen,
        afschrijvingen_boeken => plan_afschrijvingen_boeken,
        archief_koppelen => plan_archief_koppelen,
        archief_ontkoppelen => plan_archief_ontkoppelen,
        archief_uploaden => plan_archief_uploaden,
        archief_verwijderen => plan_archief_verwijderen,
        artikel_toevoegen => plan_artikel_toevoegen,
        artikel_verwijderen => plan_artikel_verwijderen,
        artikel_wijzigen => plan_artikel_wijzigen,
        artikelgroep_toevoegen => plan_artikelgroep_toevoegen,
        artikelgroep_verwijderen => plan_artikelgroep_verwijderen,
        artikelgroep_wijzigen => plan_artikelgroep_wijzigen,
        bankregel_opmerking_wijzigen => plan_bankregel_opmerking_wijzigen,
        bedrijfsgegevens_wijzigen => plan_bedrijfsgegevens_wijzigen,
        beginbalans_wijzigen => plan_beginbalans_wijzigen,
        bericht_archiveren => plan_bericht_archiveren,
        bericht_gelezen => plan_bericht_gelezen,
        bericht_versturen => plan_bericht_versturen,
        betaalbestand_maken => plan_betaalbestand_maken,
        btwaangifte_betaallink => plan_btwaangifte_betaallink,
        btwaangifte_verschil_negeren => plan_btwaangifte_verschil_negeren,
        btwaangifte_verwerken => plan_btwaangifte_verwerken,
        controleopdracht_aanvragen => plan_controleopdracht_aanvragen,
        controleopdracht_beoordelen => plan_controleopdracht_beoordelen,
        eenheid_toevoegen => plan_eenheid_toevoegen,
        eenheid_verwijderen => plan_eenheid_verwijderen,
        eenheid_wijzigen => plan_eenheid_wijzigen,
        emailsjabloon_toevoegen => plan_emailsjabloon_toevoegen,
        emailsjabloon_verwijderen => plan_emailsjabloon_verwijderen,
        emailsjabloon_wijzigen => plan_emailsjabloon_wijzigen,
        facturen_mailen => plan_facturen_mailen,
        factuur_crediteren => plan_factuur_crediteren,
        factuur_mailen => plan_factuur_mailen,
        factuur_toevoegen => plan_factuur_toevoegen,
        factuur_verwerken => plan_factuur_verwerken,
        factuur_verwijderen => plan_factuur_verwijderen,
        factuur_wijzigen => plan_factuur_wijzigen,
        factuuradres_wijzigen => plan_factuuradres_wijzigen,
        grootboekrekening_toevoegen => plan_grootboekrekening_toevoegen,
        grootboekrekening_verwijderen => plan_grootboekrekening_verwijderen,
        grootboekrekening_wijzigen => plan_grootboekrekening_wijzigen,
        icp_opgave_openen => plan_icp_opgave_openen,
        icp_opgave_wijzigen => plan_icp_opgave_wijzigen,
        icp_regel_toevoegen => plan_icp_regel_toevoegen,
        icp_regel_verwijderen => plan_icp_regel_verwijderen,
        icp_regel_wijzigen => plan_icp_regel_wijzigen,
        importregel_toevoegen => plan_importregel_toevoegen,
        importregel_verwijderen => plan_importregel_verwijderen,
        importregel_wijzigen => plan_importregel_wijzigen,
        importregels_verwerken => plan_importregels_verwerken,
        incassobestand_maken => plan_incassobestand_maken,
        kostenplaats_toevoegen => plan_kostenplaats_toevoegen,
        kostenplaats_verwijderen => plan_kostenplaats_verwijderen,
        kostenplaats_wijzigen => plan_kostenplaats_wijzigen,
        mutatie_toevoegen => plan_mutatie_toevoegen,
        mutatie_verwijderen => plan_mutatie_verwijderen,
        mutatie_wijzigen => plan_mutatie_wijzigen,
        offerte_agenda_toevoegen => plan_offerte_agenda_toevoegen,
        offerte_agenda_verwijderen => plan_offerte_agenda_verwijderen,
        offerte_agenda_wijzigen => plan_offerte_agenda_wijzigen,
        offerte_factureren => plan_offerte_factureren,
        offerte_mailen => plan_offerte_mailen,
        offerte_toevoegen => plan_offerte_toevoegen,
        offerte_verwijderen => plan_offerte_verwijderen,
        offerte_voortgang_toevoegen => plan_offerte_voortgang_toevoegen,
        offerte_voortgang_verwijderen => plan_offerte_voortgang_verwijderen,
        offerte_voortgang_wijzigen => plan_offerte_voortgang_wijzigen,
        offerte_wijzigen => plan_offerte_wijzigen,
        openpost_afboeken => plan_openpost_afboeken,
        openposten_verrekenen => plan_openposten_verrekenen,
        peppol_versturen => plan_peppol_versturen,
        project_toevoegen => plan_project_toevoegen,
        project_verwijderen => plan_project_verwijderen,
        project_wijzigen => plan_project_wijzigen,
        rekeninggroep_toevoegen => plan_rekeninggroep_toevoegen,
        rekeninggroep_verwijderen => plan_rekeninggroep_verwijderen,
        rekeninggroep_wijzigen => plan_rekeninggroep_wijzigen,
        relatie_toevoegen => plan_relatie_toevoegen,
        relatie_verwijderen => plan_relatie_verwijderen,
        relatie_wijzigen => plan_relatie_wijzigen,
        sjabloon_toevoegen => plan_sjabloon_toevoegen,
        sjabloon_verwijderen => plan_sjabloon_verwijderen,
        sjabloon_wijzigen => plan_sjabloon_wijzigen,
        standaardfactuur_toevoegen => plan_standaardfactuur_toevoegen,
        standaardfactuur_verwijderen => plan_standaardfactuur_verwijderen,
        standaardfactuur_wijzigen => plan_standaardfactuur_wijzigen,
        suppletie_verwerken => plan_suppletie_verwerken,
        uren_bij_factuur => plan_uren_bij_factuur,
        uren_factureren => plan_uren_factureren,
        uren_factuurinstellingen_wijzigen => plan_uren_factuurinstellingen_wijzigen,
        uur_toevoegen => plan_uur_toevoegen,
        uur_verwijderen => plan_uur_verwijderen,
        uur_wijzigen => plan_uur_wijzigen,
        vastactief_toevoegen => plan_vastactief_toevoegen,
        vastactief_verwijderen => plan_vastactief_verwijderen,
        vastactief_wijzigen => plan_vastactief_wijzigen,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct VoorbeeldArgs {
    /// JSON van één actie: {"actie": "<naam van de schrijftool>", "gegevens": {…}}.
    pub opdracht: String,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
pub struct AkkoordUitvoerenArgs {
    /// Exact dezelfde tekst als bij akkoord_voorbeeld.
    pub opdracht: String,
    /// De vingerafdruk uit het voorbeeld.
    pub vingerafdruk: String,
    /// Het bewijs van de goedkeuring, van akkoord.
    pub bewijs: String,
}

/// How a change ended, in the words of the contract.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Gedaan,
    /// Certainly nothing happened.
    Mislukt,
    /// Certainly nothing happened: e-Boekhouden no longer has what the user saw.
    Gewijzigd,
    Onbekend,
}

impl Status {
    fn woord(self) -> &'static str {
        match self {
            Self::Gedaan => "gedaan",
            Self::Mislukt => "mislukt",
            Self::Gewijzigd => "gewijzigd",
            Self::Onbekend => "onbekend",
        }
    }
}

type Einde = (Status, String);

/// A change as it was prepared, with everything the card and the fingerprint need.
struct Klaar {
    actie: String,
    run: Arc<Run>,
    kind: Kind,
    vrij: bool,
    wijziging: Wijziging,
    lezingen: Vec<Lezing>,
    verdwijnt: Vec<(String, String)>,
    /// Lines only the card has: what the change holds and the approval window does not say.
    erbij: Vec<approvals::Line>,
    /// Blocks only the card has, and the reads behind them are in `lezingen`.
    extra: Vec<Value>,
    /// The number e-Boekhouden proposed for a new invoice or quote, when the change leaves the number to it.
    volgend_nummer: Option<String>,
    vingerafdruk: String,
}

fn tekst_van(halt: Halt) -> String {
    match halt {
        Halt::Refused(message) | Halt::Error(message) => message,
    }
}

/// Why a change could not be made ready.
struct Niet {
    fout: String,
    /// e-Boekhouden answered every question, and with what it has now this change cannot be made (any more).
    door_inhoud: bool,
}

impl From<String> for Niet {
    fn from(fout: String) -> Self {
        Self {
            fout,
            door_inhoud: false,
        }
    }
}

impl From<&str> for Niet {
    fn from(fout: &str) -> Self {
        fout.to_owned().into()
    }
}

fn unix_nu() -> u64 {
    crate::state::now_ms() / 1000
}

#[tool_router(router = akkoord_router, vis = "pub(super)")]
impl EbMcp {
    #[tool(
        description = "Voor de goedkeuringsdienst akkoord, niet voor een AI-client: laat zien wat één wijziging zou doen, met de oude en de nieuwe waarden en een vingerafdruk. Leest alleen en voert onder geen enkele instelling iets uit.",
        annotations(
            title = "Voorbeeld voor akkoord",
            read_only_hint = true,
            open_world_hint = true
        )
    )]
    async fn akkoord_voorbeeld(
        &self,
        Parameters(args): Parameters<VoorbeeldArgs>,
    ) -> Result<CallToolResult, McpError> {
        let stand = Stand::lezen(true);
        let antwoord = match self.voorbeeld(&args.opdracht, &stand).await {
            Ok(voorbeeld) => voorbeeld,
            Err(fout) => json!({"ok": false, "fout": fout}),
        };
        debug_assert!(stand.schrijvingen().is_empty());
        log::info!(
            "akkoord_voorbeeld: {} {}",
            antwoord["soort"].as_str().unwrap_or("geen voorbeeld"),
            antwoord["vingerafdruk"]
                .as_str()
                .map(|v| &v[..8])
                .unwrap_or_default()
        );
        Ok(CallToolResult::success(vec![ContentBlock::text(
            antwoord.to_string(),
        )]))
    }

    #[tool(
        description = "Voor de goedkeuringsdienst akkoord, niet voor een AI-client: voert één wijziging uit die de gebruiker op de kaart van akkoord goedkeurde. Werkt alleen met het bewijs dat akkoord daarvoor maakt, één keer.",
        annotations(
            title = "Uitvoeren voor akkoord",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    async fn akkoord_uitvoeren(
        &self,
        Parameters(args): Parameters<AkkoordUitvoerenArgs>,
    ) -> Result<CallToolResult, McpError> {
        let (status, tekst) = match self.state.akkoord() {
            None => (
                Status::Mislukt,
                "Akkoord staat uit op deze server. Er is niets gewijzigd.".to_owned(),
            ),
            // The proof is checked and its nonce claimed before anything waits.
            Some(akkoord) => match akkoord.sleutel.claim(
                &args.opdracht,
                &args.vingerafdruk,
                &args.bewijs,
                unix_nu(),
            ) {
                Ok(()) => {
                    self.voer_uit(akkoord.clone(), args.opdracht, args.vingerafdruk)
                        .await
                }
                Err(fout) => {
                    log::warn!("akkoord_uitvoeren: bewijs geweigerd ({fout:?})");
                    let status = match fout {
                        // It may have gone through before.
                        bewijs::Ongeldig::Gebruikt | bewijs::Ongeldig::VanEerder => {
                            Status::Onbekend
                        }
                        bewijs::Ongeldig::KloptNiet | bewijs::Ongeldig::Verlopen => Status::Mislukt,
                    };
                    (status, fout.uitleg().to_owned())
                }
            },
        };
        Ok(CallToolResult::success(vec![ContentBlock::text(
            json!({"status": status.woord(), "tekst": hooguit(&tekst, 4_000)}).to_string(),
        )]))
    }
}

/// Sets `verlaten` when the call it belongs to ends before its answer: nobody waits for the outcome any more.
struct Wacht(Arc<AtomicBool>);

impl Drop for Wacht {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

impl EbMcp {
    async fn voorbeeld(&self, opdracht: &str, stand: &Arc<Stand>) -> Result<Value, String> {
        let klaar = self
            .bereid_voor(opdracht, stand)
            .await
            .map_err(|niet| niet.fout)?;
        // The names stand on the card only: what changes is the relatie by its id, which the fingerprint holds.
        let bestand = klaar.run.bestand();
        let afschrift = klaar.run.afschrift();
        let mut built = klaar.voor_de_kaart();
        if let Some(id) = klaar.relatie() {
            built.lines.push(line("Relatie", format!("id {id}")));
        }
        built.lines.extend(klaar.erbij.iter().cloned());
        let namen = stand::met(stand.clone(), self.lezer.namen(&klaar.run, &built.lines)).await;
        let soort = soort(&klaar.actie, klaar.kind);
        let kaart = kaart::maak(kaart::Invoer {
            actie: &klaar.actie,
            administratie: &administratie(&klaar.run.account),
            built: &built,
            verdwijnt: &klaar.verdwijnt,
            bestand: bestand.as_ref(),
            afschrift: afschrift.as_ref(),
            onherroepelijk: self.onherroepelijk(&klaar.actie, klaar.kind),
            samen: soort != "ingrijpend",
            namen: &namen,
            extra: klaar.extra,
        })?;
        let mut voorbeeld = json!({
            "ok": true,
            "soort": soort,
            "vrij": klaar.vrij,
            "titel": kaart.titel,
            "onder": kaart.onder,
            "kort": kaart.kort,
            "delen": kaart.delen,
            "vingerafdruk": klaar.vingerafdruk,
        });
        if let Some(groep) = kaart.groep {
            voorbeeld["groep"] = groep;
        }
        Ok(voorbeeld)
    }

    /// Whether what this change does stays done.
    fn onherroepelijk(&self, actie: &str, kind: Kind) -> bool {
        match kind {
            // A file goes to the bin of the archive, where the user can take it out again.
            Kind::Delete => actie != "archief_verwijderen",
            Kind::Send => true,
            Kind::Heavy => self.tool_router.map.get(actie).is_none_or(|route| {
                route
                    .attr
                    .annotations
                    .as_ref()
                    .and_then(|a| a.destructive_hint)
                    != Some(false)
            }),
            Kind::Change => false,
        }
    }

    /// Reads what e-Boekhouden has now and makes the change ready. Nothing goes out: `stand` keeps every request
    /// that is not a read inside, and all this holds is a `Lezer`.
    async fn bereid_voor(&self, opdracht: &str, stand: &Arc<Stand>) -> Result<Klaar, Niet> {
        const VORM: &str =
            "opdracht is geen JSON van de vorm {\"actie\": \"<naam>\", \"gegevens\": {…}}";
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Opdracht {
            actie: String,
            gegevens: serde_json::Map<String, Value>,
        }
        let Opdracht {
            actie,
            mut gegevens,
        } = serde_json::from_str(opdracht).map_err(|_| VORM.to_owned())?;
        let route = ACTIES
            .contains(&actie.as_str())
            .then(|| self.tool_router.map.get(actie.as_str()))
            .flatten()
            .ok_or_else(|| {
                format!("Er is geen wijziging {actie:?} in EB MCP. actie is de naam van een schrijftool, zoals mutatie_wijzigen.")
            })?;
        crate::lenient::fit(&mut gegevens, &route.attr.input_schema);
        // The tool would leave a field it does not know aside; on a card that must not go by in silence.
        if let Some(vreemd) = crate::lenient::unknown_field(&gegevens, &route.attr.input_schema) {
            return Err(format!("{actie} kent het veld {vreemd:?} niet.").into());
        }
        if self.state.is_updating() {
            return Err(
                "EB MCP wordt bijgewerkt en start zo opnieuw. Probeer het over een minuut weer."
                    .into(),
            );
        }
        let gegevens = Value::Object(gegevens);
        let mut account = pick_account(
            self.state.accounts.list(),
            gegevens.get("account").and_then(Value::as_str),
        )?;
        if !stand.geheugen {
            // To carry out: a session that expired is signed in first, and the account read after it, because the
            // sign-in says in which books it is.
            self.state.wek(account.id).await;
        }
        // The session first and the account after it: signed in anew between the two, every call is refused.
        if !self.state.zet_vast(account.id, stand) {
            return Err("Er wordt net ingelogd bij dit account. Probeer het zo weer.".into());
        }
        account = self
            .state
            .accounts
            .get(account.id)
            .ok_or("Dit account staat niet meer in EB MCP.")?;
        let mogelijk = [Kind::of(&actie, false), Kind::of(&actie, true)];
        if mogelijk
            .iter()
            .all(|&k| account.rights.level(k) == Level::Off)
        {
            return Err(refusal(
                &account.label,
                account.rights,
                mogelijk[0],
                self.state.headless(),
            )
            .unwrap_or_default()
            .into());
        }
        let run = Arc::new(Run {
            // No entry in the request log.
            id: 0,
            client: "akkoord".to_owned(),
            account,
            write: Some(WriteRun {
                args: gegevens.clone(),
                gate: Arc::default(),
                queued: Mutex::new(None),
                proposal: Mutex::new(None),
                file: Mutex::new(None),
                statement: Mutex::new(None),
            }),
        });
        let gemaakt = stand::met(stand.clone(), async {
            let plan =
                plan_van(&actie, self.lezer.clone(), run.clone(), gegevens.clone()).await?;
            let Plan::Wijziging(wijziging) = plan else {
                return Err(Halt::Refused(format!(
                    "Hiervoor is geen goedkeuring nodig: er hoeft niets te veranderen. Roep {actie} rechtstreeks aan."
                )));
            };
            let extra = self
                .lezer
                .extra(&run, &actie, &gegevens, &wijziging.built)
                .await?;
            Ok((wijziging, extra))
        })
        .await;
        let (wijziging, extra) = gemaakt.map_err(|halt| Niet {
            fout: tekst_van(halt),
            door_inhoud: !stand.storing(),
        })?;
        let kind = Kind::of(&actie, wijziging.heavier);
        // Read again, as `approve` does: the rights may have changed while this was prepared.
        let rechten = self
            .state
            .accounts
            .get(run.account.id)
            .map(|a| a.rights)
            .ok_or("Dit account staat niet meer in EB MCP. Er is niets gewijzigd.")?;
        if let Some(message) = refusal(&run.account.label, rechten, kind, self.state.headless()) {
            return Err(message.into());
        }
        let lezingen = stand.lezingen();
        let mut erbij = stand.erbij();
        erbij.extend(html_regels(&actie, &wijziging.built, &lezingen));
        let mut klaar = Klaar {
            volgend_nummer: volgend_nummer(&actie, &gegevens, &lezingen),
            actie,
            run,
            kind,
            vrij: rechten.level(kind) == Level::Auto,
            wijziging,
            lezingen,
            verdwijnt: stand.verdwenen(),
            erbij,
            extra,
            vingerafdruk: String::new(),
        };
        klaar.vingerafdruk = klaar.afdruk(&gegevens);
        Ok(klaar)
    }

    /// Carries out the change with a proof that holds. The work runs in a task of its own: once the change went
    /// out, it is followed to its end and gets its record, also when this answer has to come sooner.
    async fn voer_uit(
        &self,
        akkoord: Arc<Akkoord>,
        opdracht: String,
        vingerafdruk: String,
    ) -> Einde {
        let begin = Instant::now();
        let verlaten = Arc::new(AtomicBool::new(false));
        let _wacht = Wacht(verlaten.clone());
        let stand = Stand::lezen(false);
        let mut taak = tokio::spawn({
            let (this, stand) = (self.clone(), stand.clone());
            async move {
                this.werk(akkoord, opdracht, vingerafdruk, stand, begin, verlaten)
                    .await
            }
        });
        match tokio::time::timeout(UITVOEREN_MAX, &mut taak).await {
            Ok(Ok(einde)) => einde,
            Ok(Err(e)) => {
                log::error!(
                    "akkoord_uitvoeren: de taak stopte (paniek: {})",
                    e.is_panic()
                );
                (Status::Onbekend, KIJK_EERST.to_owned())
            }
            Err(_) => (Status::Onbekend, KIJK_EERST.to_owned()),
        }
    }

    async fn werk(
        &self,
        akkoord: Arc<Akkoord>,
        opdracht: String,
        vingerafdruk: String,
        stand: Arc<Stand>,
        begin: Instant,
        verlaten: Arc<AtomicBool>,
    ) -> Einde {
        const TE_LAAT: &str = "Het voorbereiden duurde te lang, dus EB MCP is er niet aan begonnen. Er is niets gewijzigd.";
        let over = VOORBEREIDEN_MAX.saturating_sub(begin.elapsed());
        let voorbereid = tokio::time::timeout(over, async {
            // One change at a time: the next one is compared with what this one left behind.
            let beurt = akkoord.beurt.clone().lock_owned().await;
            let klaar = self.bereid_voor(&opdracht, &stand).await;
            (beurt, klaar)
        })
        .await;
        let Ok((_beurt, klaar)) = voorbereid else {
            return (Status::Mislukt, TE_LAAT.to_owned());
        };
        let klaar = match klaar {
            Ok(klaar) => klaar,
            Err(Niet { fout, door_inhoud }) => {
                log::info!("akkoord_uitvoeren: niet voorbereid");
                // It could be made ready for the card: what stands in its way now came after that.
                let status = if door_inhoud {
                    Status::Gewijzigd
                } else {
                    Status::Mislukt
                };
                let fout = fout.trim_end_matches('.');
                return (status, format!("{fout}. Er is niets gewijzigd."));
            }
        };
        let kort = &klaar.vingerafdruk[..8];
        if klaar.vingerafdruk != vingerafdruk {
            log::info!("akkoord_uitvoeren: {} {kort} gewijzigd", klaar.actie);
            return (
                Status::Gewijzigd,
                "In e-Boekhouden staat nu iets anders dan op de kaart stond. Er is niets gewijzigd. Zet de wijziging opnieuw klaar, dan ziet de gebruiker hoe het nu is.".to_owned(),
            );
        }
        // The call was given up: a change nobody hears about does not start any more.
        if verlaten.load(Ordering::SeqCst) {
            log::info!("akkoord_uitvoeren: {} {kort} verlaten", klaar.actie);
            return (Status::Mislukt, ABANDONED.to_owned());
        }
        let Klaar {
            actie,
            run,
            kind,
            wijziging,
            vingerafdruk,
            ..
        } = klaar;
        let id = self.noteer(&run, &actie, kind, &wijziging.built);
        self.lezer.vergeet();
        stand.uitvoeren();
        let titel = kaart::schoon(&wijziging.built.title);
        let abonnementen =
            (actie == "abonnementen_factureren").then(|| aantal_in(&wijziging.built.title));
        // In a task of its own, so a panic halfway still ends the record: the change may have gone out.
        let resultaat = tokio::spawn(stand::met(
            stand.clone(),
            (wijziging.doen)(self.clone(), run.clone(), wijziging.built),
        ))
        .await
        .unwrap_or_else(|_| Err(Halt::Error(CUT_OFF.to_owned())));
        let (status, mut uitleg) = beoordeel(&resultaat, &stand.schrijvingen());
        if let (Some(gevraagd), Ok(data)) = (abonnementen, &resultaat)
            && let Some(gemaakt) = data
                .get("createdIds")
                .and_then(Value::as_array)
                .map(Vec::len)
            && gemaakt != gevraagd
        {
            uitleg.push_str(&format!(
                " Let op: goedgekeurd voor {gevraagd} abonnementen, gemaakt {gemaakt} facturen."
            ));
        }
        self.rond_af(&run, id, resultaat, status, &uitleg);
        log::info!(
            "akkoord_uitvoeren: {actie} {} {}",
            &vingerafdruk[..8],
            status.woord()
        );
        let slot = format!("Zie akkoord_status, voorstel {id}.");
        let tekst = match status {
            Status::Gedaan => format!("Gedaan: {titel}. {uitleg} {slot}"),
            Status::Onbekend => format!("{titel}: {uitleg} {slot}"),
            _ => format!("Niet gedaan: {titel}. {uitleg} {slot}"),
        };
        (
            status,
            tekst.split_whitespace().collect::<Vec<_>>().join(" "),
        )
    }

    /// The change in the history of approvals, as every change that goes out has one.
    fn noteer(&self, run: &Run, tool: &str, kind: Kind, built: &Built) -> u64 {
        let ask = Ask {
            account_id: run.account.id,
            account: run.account.label.clone(),
            client: run.client.clone(),
            tool: tool.to_owned(),
            title: built.title.clone(),
            lines: built.lines.clone(),
            danger: kind != Kind::Change,
            file: run.bestand(),
            statement: run.afschrift(),
        };
        let technical = Technical {
            args: run
                .write
                .as_ref()
                .map(|w| w.args.clone())
                .unwrap_or_default(),
            body: built.body.clone(),
            log_id: None,
        };
        let id = self.state.approvals.record_approved(
            ask,
            technical,
            "Goedgekeurd op de kaart van akkoord".to_owned(),
            crate::state::now_ms(),
        );
        let _ = self.state.events.send(AppEvent::ApprovalsChanged);
        id
    }

    fn rond_af(
        &self,
        run: &Run,
        id: u64,
        resultaat: Result<Value, Halt>,
        status: Status,
        uitleg: &str,
    ) {
        let nu = crate::state::now_ms();
        let approvals = &self.state.approvals;
        let vorm = |data: Value| json!({"account": run.account.label, "administratie": run.account.administration, "data": data});
        match (resultaat, status) {
            (Ok(data), Status::Gedaan) => {
                let note = opmerking(&data);
                approvals.finish_noted(id, Ok(&vorm(data)), note, nu);
            }
            (Ok(data), Status::Onbekend) => {
                approvals.finish_unknown(id, &vorm(data), uitleg.to_owned(), nu)
            }
            (Err(_), Status::Onbekend) => {
                approvals.finish_unknown(id, &Value::Null, uitleg.to_owned(), nu)
            }
            _ => approvals.finish(id, Err(uitleg.to_owned()), nu),
        }
        let _ = self.state.events.send(AppEvent::ApprovalsChanged);
    }
}

const KIJK_EERST: &str = "Of dit in e-Boekhouden is uitgevoerd, is niet zeker. Kijk daar eerst voordat dit opnieuw wordt geprobeerd.";

/// What did not come of a change that is done.
fn opmerking(data: &Value) -> Option<String> {
    // A payment file with fewer payments than asked for, and write-offs that did not go through.
    let aantal = data
        .get("let_op_aantal")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let fouten: Vec<String> = ["fouten", "errorMessages"]
        .iter()
        .filter_map(|veld| data.get(*veld)?.as_array())
        .flatten()
        .map(|fout| {
            fout.as_str()
                .map_or_else(|| fout.to_string(), str::to_owned)
        })
        .collect();
    let fouten = (!fouten.is_empty()).then(|| format!("Niet gelukt: {}", fouten.join("; ")));
    let alles: Vec<String> = [
        aantal,
        fouten,
        missed(data),
        afschrift::missed(data),
        not_sent_to_bank(data),
    ]
    .into_iter()
    .flatten()
    .collect();
    (!alles.is_empty()).then(|| alles.join(" "))
}

/// How a change ended, from what the tool made of it and from what e-Boekhouden answered to each request. Only
/// what is certain counts as done or as not done; the rest is `Onbekend`.
fn beoordeel(resultaat: &Result<Value, Halt>, schrijvingen: &[Afloop]) -> Einde {
    let een = |afloop| schrijvingen.contains(&afloop);
    match resultaat {
        Ok(data) => {
            if let Some(uitleg) = outcome_unknown(data) {
                return (Status::Onbekend, uitleg);
            }
            let bank_onzeker = data["naar_bank"]["uitkomst"] == json!("onbekend");
            if een(Afloop::Onzeker) || bank_onzeker {
                let uitleg = opmerking(data).map_or_else(
                    || KIJK_EERST.to_owned(),
                    |wat| format!("{wat}. Kijk eerst in e-Boekhouden voordat dit opnieuw wordt geprobeerd."),
                );
                let wel = resultaatregels(data).join(" ");
                return (Status::Onbekend, format!("{uitleg} {wel}"));
            }
            // Invoices for subscriptions: what e-Boekhouden made and what it could not make come side by side.
            let gemaakt = data
                .get("createdIds")
                .and_then(Value::as_array)
                .map(Vec::len);
            if gemaakt == Some(0) {
                let wat = opmerking(data).unwrap_or_default();
                return (
                    Status::Onbekend,
                    format!("e-Boekhouden meldt geen enkele gemaakte factuur. {wat} {KIJK_EERST}"),
                );
            }
            if !een(Afloop::Gelukt) {
                return (
                    Status::Mislukt,
                    format!(
                        "Er is niets gewijzigd. {}",
                        data.get("let_op")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                    ),
                );
            }
            let mut uitleg = resultaatregels(data).join(" ");
            if let Some(wat) = opmerking(data) {
                uitleg.push_str(&format!(" Let op: {wat}"));
            }
            (Status::Gedaan, uitleg)
        }
        Err(halt) => {
            let (Halt::Refused(message) | Halt::Error(message)) = halt;
            if een(Afloop::Onzeker) {
                (Status::Onbekend, format!("{message} {KIJK_EERST}"))
            } else if een(Afloop::Gelukt) {
                (
                    Status::Onbekend,
                    format!("{message} Een deel is wel uitgevoerd. {KIJK_EERST}"),
                )
            } else {
                (Status::Mislukt, format!("{message} Er is niets gewijzigd."))
            }
        }
    }
}

/// What the answer of e-Boekhouden gives that is of use afterwards: numbers, names and links.
fn resultaatregels(data: &Value) -> Vec<String> {
    const TOON: &[(&str, &str)] = &[
        ("mutNr", "Mutatienummer"),
        ("mutatie_nr", "Mutatienummer"),
        ("nummer", "Nummer"),
        ("factuurnummer", "Factuurnummer"),
        ("factuurNummer", "Factuurnummer"),
        ("id", "Id"),
        ("bestand_id", "Id in het archief"),
        ("link", "Link"),
        ("pad", "Opgeslagen als"),
        ("regels_ingelezen", "Regels ingelezen"),
        ("countMutatie", "Geboekte mutaties"),
        ("countErrors", "Niet gelukt"),
        ("gevraagd", "Betalingen gevraagd"),
        ("aantal", "Betalingen in het bestand"),
        ("let_op", "Let op"),
    ];
    let mut uit = Vec::new();
    if let Some(ids) = data.get("createdIds").and_then(Value::as_array) {
        uit.push(format!("Gemaakte facturen: {}.", ids.len()));
    }
    for deel in [Some(data), data.get("factuur"), data.get("offerte")]
        .into_iter()
        .flatten()
    {
        for (veld, naam) in TOON {
            let waarde = match deel.get(*veld) {
                Some(Value::String(tekst)) if !tekst.trim().is_empty() => kaart::schoon(tekst),
                Some(Value::Number(getal)) => getal.to_string(),
                _ => continue,
            };
            uit.push(format!("{naam}: {}.", waarde.trim_end_matches('.')));
        }
    }
    uit
}

/// At most `max` characters, and it says so when something fell off.
fn hooguit(tekst: &str, max: usize) -> String {
    if kaart::lengte(tekst) <= max {
        return tekst.to_owned();
    }
    const ROND: &str = "… (de rest staat bij akkoord_status)";
    let begin = kaart::eerste(tekst, max - kaart::lengte(ROND));
    format!("{begin}{ROND}")
}

fn soort(actie: &str, kind: Kind) -> &'static str {
    if INGRIJPEND.contains(&actie) {
        return "ingrijpend";
    }
    match kind {
        Kind::Change => "wijzigen",
        Kind::Delete => "verwijderen",
        Kind::Send => "versturen",
        Kind::Heavy => "ingrijpend",
    }
}

fn administratie(account: &Account) -> String {
    match account.administration.as_deref().map(str::trim) {
        Some(naam) if !naam.is_empty() && !naam.eq_ignore_ascii_case(account.label.trim()) => {
            format!("{naam} (account {})", account.label)
        }
        _ => account.label.clone(),
    }
}

/// The number e-Boekhouden proposed, when the user gave none for a new invoice or quote. Two new invoices on one
/// card get the same proposal, and the first one uses it up: which number it becomes is e-Boekhouden's.
fn volgend_nummer(actie: &str, gegevens: &Value, lezingen: &[Lezing]) -> Option<String> {
    let path = match actie {
        "factuur_toevoegen" | "offerte_factureren" => "factuur/nextfactuurnummer",
        "offerte_toevoegen" => "offerte/nummer/next",
        _ => return None,
    };
    let zelf = gegevens
        .get("nummer")
        .and_then(Value::as_str)
        .is_some_and(|n| !n.trim().is_empty());
    lezingen
        .iter()
        .find(|l| l.path == path && !zelf)
        .and_then(|l| l.json.as_str())
        .filter(|nummer| !nummer.is_empty())
        .map(str::to_owned)
}

impl Klaar {
    /// The relatie of the invoice, subscription or quote this is about, when the lines do not say it.
    fn relatie(&self) -> Option<u64> {
        let genoemd = |l: &approvals::Line| {
            ["Relatie", "Aan"]
                .iter()
                .any(|naam| l.label.starts_with(naam))
                || l.label.starts_with("Betaling ")
        };
        if self.wijziging.built.lines.iter().any(genoemd) {
            return None;
        }
        self.lezingen
            .iter()
            .filter(|l| {
                ["factuur/", "abonnement/", "offerte/"]
                    .iter()
                    .any(|soort| l.path.starts_with(soort))
            })
            .find_map(|l| l.json.get("relatieId").and_then(Value::as_u64))
            .filter(|id| *id > 0)
    }

    /// The change as the card tells it: a number that is still e-Boekhouden's to give is said to be so.
    fn voor_de_kaart(&self) -> Built {
        let built = &self.wijziging.built;
        let Some(nummer) = &self.volgend_nummer else {
            return Built {
                body: Value::Null,
                title: built.title.clone(),
                lines: built.lines.clone(),
            };
        };
        Built {
            body: Value::Null,
            title: built.title.replace(&format!(" {nummer}"), ""),
            lines: built
                .lines
                .iter()
                .cloned()
                .map(|mut l| {
                    if l.value == *nummer && is_nummer(&l.label) {
                        l.value = format!(
                            "het eerstvolgende vrije nummer, nu {nummer} (kan nog hoger worden)"
                        );
                    }
                    l
                })
                .collect(),
        }
    }

    /// The fingerprint: over everything that changes or leaves, and everything it was prepared from.
    fn afdruk(&self, gegevens: &Value) -> String {
        let built = &self.wijziging.built;
        let bestand = self.run.bestand().map(|b| {
            json!({"naam": b.name, "grootte": b.size, "sha256": b.sent.as_deref().map(bewijs::sha256)})
        });
        let afschrift = self.run.afschrift().map(|a| {
            json!({"alles": bewijs::sha256(format!("{a:?}").as_bytes()), "gekozen": a.chosen().iter().map(|r| json!([r.line, crate::statement::iso(r.date), r.description, r.cents])).collect::<Vec<_>>()})
        });
        let regels: Vec<Value> = built
            .lines
            .iter()
            .chain(&self.erbij)
            .map(|l| json!([l.label, l.value, l.oud, l.nieuw]))
            .collect();
        let mut alles = json!({
            "versie": 1,
            "account": self.run.account.id,
            "administratie": administratie(&self.run.account),
            "actie": self.actie,
            "gegevens": gegevens,
            "soort": soort(&self.actie, self.kind),
            "titel": built.title,
            "verzoek": built.body,
            "regels": regels,
            "verdwijnt": self.verdwijnt,
            "extra": self.extra,
            "bestand": bestand,
            "afschrift": afschrift,
            "gelezen": gelezen_deel(&self.lezingen, gegevens, soort(&self.actie, self.kind) == "ingrijpend"),
        });
        if let Some(nummer) = &self.volgend_nummer {
            zonder_nummer(&mut alles, nummer);
        }
        // The keys of a JSON object are sorted here, so the same content is always the same text.
        bewijs::sha256(alles.to_string().as_bytes())
    }
}

/// Whether a field or a line holds the number of the invoice or quote itself.
fn is_nummer(naam: &str) -> bool {
    ["nummer", "factuurnummer", "offertenummer"].contains(&naam.to_lowercase().as_str())
}

/// Takes the proposed number out of what the change says about itself: the field and the line with the number, and
/// the number in the title. The same text anywhere else stays.
fn zonder_nummer(alles: &mut Value, nummer: &str) {
    fn verzoek(value: &mut Value, nummer: &str) {
        match value {
            Value::Array(items) => items.iter_mut().for_each(|v| verzoek(v, nummer)),
            Value::Object(fields) => {
                for (naam, waarde) in fields {
                    if is_nummer(naam) && waarde.as_str() == Some(nummer) {
                        *waarde = json!("volgend nummer");
                    } else {
                        verzoek(waarde, nummer);
                    }
                }
            }
            _ => {}
        }
    }
    verzoek(&mut alles["verzoek"], nummer);
    for regel in alles["regels"].as_array_mut().into_iter().flatten() {
        if regel[0].as_str().is_some_and(is_nummer) && regel[1].as_str() == Some(nummer) {
            regel[1] = json!("volgend nummer");
        }
    }
    let titel = alles["titel"].as_str().and_then(|titel| {
        let (voor, na) = titel.split_once(nummer)?;
        ["Factuur ", "Offerte "]
            .contains(&voor)
            .then(|| format!("{voor}volgend nummer{na}"))
    });
    if let Some(titel) = titel {
        alles["titel"] = json!(titel);
    }
}

/// What an HTML text in the change holds and its plain words on the card do not show: where a link or an image
/// leads, and anything a mail program may show in another way than it is written.
fn html_regels(actie: &str, built: &Built, lezingen: &[Lezing]) -> Vec<approvals::Line> {
    fn teksten<'a>(naam: &'a str, value: &'a Value, uit: &mut Vec<(&'a str, &'a str)>) {
        match value {
            Value::String(tekst) => uit.push((naam, tekst)),
            Value::Array(items) => items.iter().for_each(|v| teksten(naam, v, uit)),
            Value::Object(fields) => fields.iter().for_each(|(n, v)| teksten(n, v, uit)),
            _ => {}
        }
    }
    let mut nieuw = Vec::new();
    teksten("", &built.body, &mut nieuw);
    let mut oud = Vec::new();
    for lezing in lezingen {
        // Only a record that is edited has an old text. What a template gives a mail goes out as it is.
        if actie.ends_with("_wijzigen") {
            teksten("", &lezing.json, &mut oud);
        }
        // e-Boekhouden takes the text of a reminder from the template itself.
        if actie == "aanmaning_versturen" && lezing.path.starts_with("aanmaansjabloon/") {
            teksten("", &lezing.json["tekstEmail"], &mut nieuw);
        }
    }
    let mut uit: Vec<approvals::Line> = Vec::new();
    for (naam, tekst) in nieuw {
        if !tekst.contains('<') || oud.contains(&(naam, tekst)) {
            continue;
        }
        let was = oud
            .iter()
            .find(|(n, t)| *n == naam && !naam.is_empty() && !t.trim().is_empty())
            .map(|(_, t)| *t);
        let (links, eerst) = (targets(tekst), was.and_then(targets));
        const LINKS: &str = "Links en afbeeldingen in het bericht";
        if links != eerst && !built.lines.iter().any(|l| l.label == LINKS) {
            let nu = links.unwrap_or_else(|| "geen".to_owned());
            uit.push(match was {
                Some(_) => line(LINKS, nu).was(eerst.unwrap_or_else(|| "geen".to_owned())),
                None => line(LINKS, nu),
            });
        }
        if verbergt(tekst) {
            uit.push(line("Het bericht met zijn opmaak (html)", tekst));
        }
    }
    uit.dedup();
    uit
}

/// Whether the plain words of an HTML text may differ from what a reader gets to see: a `<` that opens no tag, a
/// comment, a style, or a tag that is no plain markup.
fn verbergt(html: &str) -> bool {
    const GEWOON: &[&str] = &[
        "a", "b", "br", "div", "em", "h1", "h2", "h3", "h4", "hr", "i", "img", "li", "ol", "p",
        "span", "strong", "table", "tbody", "td", "th", "thead", "tr", "u", "ul",
    ];
    html.split('<').skip(1).any(|deel| {
        let Some((tag, _)) = deel.split_once('>') else {
            return true;
        };
        let tag = tag.trim_start_matches('/').to_lowercase();
        let naam: String = tag
            .chars()
            .take_while(char::is_ascii_alphanumeric)
            .collect();
        !GEWOON.contains(&naam.as_str())
            || ["style", "hidden", "class"].iter().any(|w| tag.contains(w))
    })
}

/// What of the answers belongs in the fingerprint. A record that was read whole (its path names an id) counts
/// whole. Of a list only the rows the change names count: another invoice coming in, or the first of two payments
/// of one card going out, must not stop it. What the change takes from other rows is in its lines and its
/// request. A change that reaches further counts its lists whole.
fn gelezen_deel(lezingen: &[Lezing], gegevens: &Value, alles: bool) -> Vec<Value> {
    /// Lists that say what codes mean. What the change takes from them is in its lines and its request.
    const LIJSTEN: &[&str] = &[
        "btwinfo/all",
        "factuur/nextfactuurnummer",
        "grootboekrekening/gridtable",
        "offerte/nummer/next",
        "user",
    ];
    let mut genoemd = BTreeSet::new();
    waarden(gegevens, &mut genoemd);
    let mut uit = BTreeSet::new();
    for lezing in lezingen {
        if LIJSTEN.contains(&lezing.path.as_str()) {
            continue;
        }
        let nummer = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
        // The lines of one invoice and the files of one booking come by query.
        let van = ["factid", "koppelid"];
        let record = lezing.path.split('/').any(nummer)
            || lezing
                .query
                .iter()
                .any(|(naam, _)| van.contains(&naam.to_lowercase().as_str()));
        let mut json = named_rows(lezing.json.clone());
        zonder_ruis(&mut json);
        if !record && !alles {
            let rijen = match &json {
                Value::Array(rijen) => rijen.clone(),
                other => other
                    .get("data")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default(),
            };
            json = Value::Array(
                rijen
                    .into_iter()
                    .filter(|rij| gaat_over(rij, &genoemd))
                    .collect(),
            );
            if json == json!([]) {
                continue;
            }
        }
        uit.insert(json!([lezing.path, lezing.query, json]).to_string());
    }
    uit.into_iter().map(Value::String).collect()
}

/// Whether a row of a list is one the change names, by its id or its number.
fn gaat_over(rij: &Value, genoemd: &BTreeSet<String>) -> bool {
    const NAMEN: &[&str] = &[
        "id",
        "nr",
        "mutnr",
        "mutatienr",
        "koppelid",
        "nummer",
        "factuur",
        "factuurnummer",
    ];
    rij.as_object().is_some_and(|velden| {
        velden.iter().any(|(naam, waarde)| {
            NAMEN.contains(&naam.to_lowercase().as_str())
                && scalair(waarde).is_some_and(|w| genoemd.contains(&w))
        })
    })
}

fn scalair(value: &Value) -> Option<String> {
    match value {
        Value::String(tekst) => Some(tekst.trim().to_owned()).filter(|t| !t.is_empty()),
        Value::Number(getal) => Some(getal.to_string()),
        _ => None,
    }
}

fn waarden(value: &Value, uit: &mut BTreeSet<String>) {
    match value {
        Value::Array(items) => items.iter().for_each(|v| waarden(v, uit)),
        Value::Object(fields) => fields.values().for_each(|v| waarden(v, uit)),
        scalar => uit.extend(scalair(scalar)),
    }
}

/// Leaves out what changes by itself between two reads of the same record: keys of a session, and a running
/// balance.
fn zonder_ruis(value: &mut Value) {
    match value {
        Value::Array(items) => items.iter_mut().for_each(zonder_ruis),
        Value::Object(fields) => {
            fields.retain(|naam, _| {
                let naam = naam.to_lowercase();
                !matches!(naam.as_str(), "saldo" | "timestamp")
                    && !["token", "sessionhash", "downloadurl"]
                        .iter()
                        .any(|ruis| naam.contains(ruis))
            });
            fields.values_mut().for_each(zonder_ruis);
        }
        _ => {}
    }
}

impl Run {
    fn bestand(&self) -> Option<approvals::Attachment> {
        let write = self.write.as_ref()?;
        write.file.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn afschrift(&self) -> Option<crate::statement::Statement> {
        let write = self.write.as_ref()?;
        write
            .statement
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Lezer {
    /// The names of the relaties the lines of a change name by id. One that cannot be read keeps its number.
    async fn namen(&self, run: &Run, lines: &[approvals::Line]) -> HashMap<u64, String> {
        let mut namen = HashMap::new();
        for id in kaart::relaties(lines).into_iter().take(25) {
            let Ok(relatie) = self.relatie_nu(run, id).await else {
                continue;
            };
            let veld = |naam: &str| {
                relatie
                    .get(naam)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .trim()
                    .to_owned()
            };
            let (naam, code) = (veld("bedrijf"), veld("code"));
            if !naam.is_empty() {
                let naam = if code.is_empty() {
                    naam
                } else {
                    format!("{naam} (relatiecode {code})")
                };
                namen.insert(id, naam);
            }
        }
        namen
    }

    /// What the card needs and the tool itself does not read: the lines of an invoice or quote that is booked or
    /// sent, and the list behind a change in bulk. All of it counts in the fingerprint.
    async fn extra(
        &self,
        run: &Run,
        actie: &str,
        gegevens: &Value,
        built: &Built,
    ) -> Result<Vec<Value>, Halt> {
        let id = gegevens.get("id").and_then(Value::as_u64);
        match actie {
            "factuur_verwerken" => {
                let id = id.unwrap_or_default();
                // The date, the relatie and the texts: the list the tool reads has only a part of them.
                self.fetch(run, &format!("factuur/{id}"), Vec::new())
                    .await?;
                self.factuurregels(run, &[id]).await
            }
            "factuur_mailen" | "peppol_versturen" => {
                self.factuurregels(run, &[id.unwrap_or_default()]).await
            }
            "facturen_mailen" => {
                let ids: Vec<u64> = gegevens["ids"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_u64)
                    .collect();
                self.factuurregels(run, &ids).await
            }
            "offerte_mailen" => {
                let id = id.unwrap_or_default();
                let regels = self
                    .fetch(
                        run,
                        &format!("offerteregel/getbyofferteid/{id}"),
                        Vec::new(),
                    )
                    .await?;
                regeltabel(&[(String::new(), regels)])
            }
            "aanmaning_versturen" if gegevens["facturen_als_bijlage"] == json!(true) => {
                // The open post names an invoice by its number only, so what is in the file cannot be compared.
                Err(Halt::Error(
                    "Een herinnering met de facturen als bijlage kan niet op een kaart: EB MCP kan niet laten zien wat er dan meegaat. Laat facturen_als_bijlage weg, en mail een factuur zo nodig met factuur_mailen."
                        .into(),
                ))
            }
            "afschrift_inlezen" => {
                let mut lijst = vec![let_op(
                    "Na het inlezen boekt e-Boekhouden meteen elke bankregel die bij een automatische importregel past. Welke dat zijn, kiest e-Boekhouden. De importregels staan hieronder.",
                )];
                lijst.extend(self.importregels_tabel(run).await?);
                Ok(lijst)
            }
            "importregels_verwerken" => {
                let regels: Vec<Vec<String>> = self
                    .hele_lijst(run, "import/gridtable", 2_000)
                    .await?
                    .iter()
                    .map(|rij| {
                        vec![
                            dag(rij, &["mutdatum"]),
                            kaart::cel(&woord(rij, &["mutomschrijving"])),
                            geld(rij, &["mutbedrag"]),
                        ]
                    })
                    .collect();
                let totaal = samen(regels.len(), "bankregels", 3);
                // The tool counts them with another call.
                let geteld = built.lines.first().map(|l| l.value.as_str());
                let mut lijst = Vec::new();
                if geteld != Some(regels.len().to_string().as_str()) {
                    lijst.push(let_op(&format!(
                        "e-Boekhouden telt {} niet verwerkte bankregels en geeft er {} in de lijst hieronder.",
                        geteld.unwrap_or("een onbekend aantal"),
                        regels.len()
                    )));
                }
                lijst.extend(kaart::tabellen(
                    &["Bankregel", "Omschrijving", "Bedrag"],
                    regels,
                    totaal,
                ));
                lijst.extend(self.importregels_tabel(run).await?);
                Ok(lijst)
            }
            "abonnementen_factureren" => self.abonnementen_tabel(run, gegevens, built).await,
            _ => Ok(Vec::new()),
        }
    }

    /// Every row of a list, page by page.
    async fn hele_lijst(&self, run: &Run, path: &str, limit: u32) -> Result<Vec<Value>, Halt> {
        let mut rijen: Vec<Value> = Vec::new();
        for _ in 0..25 {
            let query = vec![
                ("offset".to_owned(), rijen.len().to_string()),
                ("limit".to_owned(), limit.to_string()),
                ("orderBy".to_owned(), String::new()),
                ("sortDirection".to_owned(), String::new()),
            ];
            let blad = named_rows(self.fetch(run, path, query).await?);
            let nieuw = blad
                .get("data")
                .and_then(Value::as_array)
                .cloned()
                .ok_or_else(|| onleesbaar(path))?;
            let totaal = blad.get("rowCount").and_then(Value::as_u64);
            let leeg = nieuw.is_empty();
            let vol = nieuw.len() >= limit as usize;
            rijen.extend(nieuw);
            match totaal {
                _ if leeg => return Ok(rijen),
                Some(totaal) if rijen.len() as u64 >= totaal => return Ok(rijen),
                None if !vol => return Ok(rijen),
                _ => {}
            }
        }
        Err(Halt::Error(
            "Deze lijst is te lang om hier helemaal te laten zien. Doe dit in e-Boekhouden zelf."
                .into(),
        ))
    }

    /// The lines of invoices that are booked or sent as they are now.
    async fn factuurregels(&self, run: &Run, ids: &[u64]) -> Result<Vec<Value>, Halt> {
        // Each invoice takes up to four reads, and e-Boekhouden gets sixty a minute.
        const HOOGSTENS: usize = 12;
        if ids.len() > HOOGSTENS {
            return Err(Halt::Error(format!(
                "Op één kaart passen hoogstens {HOOGSTENS} facturen. Zet de andere op een volgende kaart."
            )));
        }
        let mut alles = Vec::with_capacity(ids.len());
        for id in ids {
            let query = vec![("factid".to_owned(), id.to_string())];
            let regels = self.fetch(run, "factuuritem/griditems", query).await?;
            alles.push((factuur_van(*id), regels));
        }
        regeltabel(&alles)
    }

    async fn importregels_tabel(&self, run: &Run) -> Result<Vec<Value>, Halt> {
        // The list leaves out the btw, and whether a rule is on: each rule is read by itself.
        const HOOGSTENS: usize = 40;
        let lijst = self.hele_lijst(run, "importregel/gridtable", 500).await?;
        if lijst.len() > HOOGSTENS {
            return Err(Halt::Error(format!(
                "Er zijn {} automatische importregels, en EB MCP kan er op één kaart hoogstens {HOOGSTENS} nakijken. Doe dit in e-Boekhouden zelf.",
                lijst.len()
            )));
        }
        let mut heel = Vec::with_capacity(lijst.len());
        for rij in &lijst {
            let id = gelijk(rij, "id")
                .and_then(Value::as_u64)
                .ok_or_else(|| onleesbaar("importregel/gridtable"))?;
            heel.push(
                self.fetch(run, &format!("importregel/{id}"), Vec::new())
                    .await?,
            );
        }
        let regels: Vec<Vec<String>> = lijst
            .iter()
            .zip(&heel)
            .map(|(rij, heel)| {
                let cel = |naam: &str| gelijk(rij, naam).and_then(scalair).unwrap_or_default();
                // What does not read for certain gives no card: it would show another rule than the one that books.
                let fout = |()| onleesbaar("importregel");
                let bedrag = |naam: &str| {
                    optional(gelijk(rij, naam), read_f64)
                        .map(|b| b.filter(|b| *b != 0.0).map(kaart::bedrag))
                        .map_err(fout)
                };
                let mut zoekt: Vec<String> =
                    [cel("bijaf"), cel("omschrijving"), cel("omschrijving2")]
                        .into_iter()
                        .filter(|t| !t.is_empty())
                        .collect();
                zoekt.extend(bedrag("bedragvan")?.map(|b| format!("vanaf {b}")));
                zoekt.extend(bedrag("bedragtot")?.map(|b| format!("tot {b}")));
                if zoekt.is_empty() {
                    zoekt.push(format!("importregel {}", cel("id")));
                }
                let actief = gelijk(heel, "actief").and_then(read_bool);
                if !actief.ok_or(()).map_err(fout)? {
                    zoekt.push("staat uit".to_owned());
                }
                let mut boekt = cel("tegenrekening");
                let plaats = optional(gelijk(heel, "kostenplaatsid"), read_u64).map_err(fout)?;
                if let Some(id) = plaats.filter(|id| *id > 0) {
                    boekt.push_str(&format!(", kostenplaats {id}"));
                }
                let btw = optional(gelijk(heel, "mutatiebtwcode"), |v| {
                    v.as_str().map(str::to_owned).or_else(|| scalair(v))
                })
                .map_err(fout)?;
                Ok(vec![
                    kaart::cel(&zoekt.join(", ")),
                    kaart::cel(&cel("mutatiesoort")),
                    kaart::cel(&boekt),
                    btw.unwrap_or_default(),
                ])
            })
            .collect::<Result<_, Halt>>()?;
        if regels.is_empty() {
            return Ok(vec![let_op("Er zijn nu geen automatische importregels.")]);
        }
        let totaal = samen(regels.len(), "importregels", 4);
        Ok(kaart::tabellen(
            &["Importregel zoekt op", "Boekt als", "Tegenrekening", "Btw"],
            regels,
            totaal,
        ))
    }

    /// The subscriptions that get an invoice. e-Boekhouden only gives their number, so they are worked out from
    /// their dates, and there is only a card when exactly one reading of its window gives that number.
    async fn abonnementen_tabel(
        &self,
        run: &Run,
        gegevens: &Value,
        built: &Built,
    ) -> Result<Vec<Value>, Halt> {
        const DATUM: &[&str] = &["expiratie", "prolongatie"];
        let rijen = self
            .hele_lijst(run, "abonnement/gridtable", MAX_ROWS)
            .await?;
        let aantal = aantal_in(&built.title);
        let (y, m, d) = today();
        let vandaag = chrono::NaiveDate::from_ymd_opt(y, m, d);
        let tot = vandaag.and_then(|dag| match gegevens["venster"].as_str() {
            None | Some("verlopen") => Some(dag),
            Some("week") => dag.checked_add_days(chrono::Days::new(7)),
            Some("twee_weken") => dag.checked_add_days(chrono::Days::new(14)),
            Some("maand") => dag.checked_add_months(chrono::Months::new(1)),
            Some("twee_maanden") => dag.checked_add_months(chrono::Months::new(2)),
            Some(_) => None,
        });
        let keuze = tot
            .zip(vandaag)
            .and_then(|(tot, vandaag)| welke_abonnementen(&rijen, DATUM, vandaag, tot, aantal))
            .ok_or_else(|| {
                Halt::Error(
                    "EB MCP kan niet met zekerheid laten zien welke abonnementen een factuur krijgen, dus hier komt geen kaart voor. Doe dit in e-Boekhouden zelf, bij Facturen > Abonnementen."
                        .into(),
                )
            })?;
        // What each invoice will hold: two reads a subscription, and e-Boekhouden gets sixty a minute.
        const HOOGSTENS: usize = 25;
        if keuze.len() > HOOGSTENS {
            return Err(Halt::Error(format!(
                "Dit zijn {} abonnementen, en EB MCP kan er op één kaart hoogstens {HOOGSTENS} nakijken. Kies een korter venster, of doe dit in e-Boekhouden zelf.",
                keuze.len()
            )));
        }
        let mut inhoud = Vec::with_capacity(keuze.len());
        for rij in &keuze {
            let id = gelijk(rij, "id")
                .and_then(Value::as_u64)
                .ok_or_else(|| onleesbaar("abonnement/gridtable"))?;
            self.fetch(run, &format!("abonnement/{id}"), Vec::new())
                .await?;
            let query = vec![("factid".to_owned(), id.to_string())];
            inhoud.push((
                format!("Abonnement {}", woord(rij, &["nummer", "naam"])),
                self.fetch(run, "factuuritem/griditems", query).await?,
            ));
        }
        let regels: Vec<Vec<String>> = keuze
            .iter()
            .map(|rij| {
                vec![
                    kaart::cel(&woord(rij, &["nummer", "naam"])),
                    kaart::cel(&woord(rij, &["bedrijf", "relatienaam", "relatie"])),
                    dag(rij, DATUM),
                    geld(rij, &["totaal", "bedrag"]),
                ]
            })
            .collect();
        let totaal = samen(regels.len(), "abonnementen", 4);
        let mut lijst = vec![let_op(
            "Deze abonnementen leidt EB MCP af uit hun prolongatiedatum, en hun aantal klopt met dat van e-Boekhouden. e-Boekhouden kiest ze zelf op het moment van uitvoeren.",
        )];
        lijst.extend(kaart::tabellen(
            &["Abonnement", "Relatie", "Prolongatiedatum", "Bedrag"],
            regels,
            totaal,
        ));
        lijst.extend(regeltabel(&inhoud)?);
        Ok(lijst)
    }
}

/// The invoice by its number, as this call read it before.
fn factuur_van(id: u64) -> String {
    let path = format!("factuur/{id}");
    let nummer = stand::nu()
        .map(|stand| stand.lezingen())
        .unwrap_or_default()
        .iter()
        .find(|l| l.path == path)
        .and_then(|l| gelijk(&l.json, "nummer").and_then(scalair));
    format!("Factuur {}", nummer.unwrap_or_else(|| format!("id {id}")))
}

fn let_op(tekst: &str) -> Value {
    json!({"soort": "let", "tekst": tekst})
}

/// "Facturen maken voor 3 abonnementen": 3.
fn aantal_in(titel: &str) -> usize {
    titel
        .split_whitespace()
        .find_map(|woord| woord.parse().ok())
        .unwrap_or(0)
}

fn onleesbaar(path: &str) -> Halt {
    Halt::Error(format!(
        "e-Boekhouden gaf {path} in een onbekende vorm terug"
    ))
}

/// The line under a table of `breed` columns.
fn samen(aantal: usize, wat: &str, breed: usize) -> Vec<String> {
    let mut totaal = vec![String::new(); breed];
    totaal[0] = "Samen".to_owned();
    totaal[1] = format!("{aantal} {wat}");
    totaal
}

/// The subscriptions whose date falls in the window: before or on its last day, with or without the ones that
/// expired already. Those four readings must leave one set of the size e-Boekhouden counted.
fn welke_abonnementen<'a>(
    rijen: &'a [Value],
    datum: &[&str],
    vandaag: chrono::NaiveDate,
    tot: chrono::NaiveDate,
    aantal: usize,
) -> Option<Vec<&'a Value>> {
    let mut met_dag = Vec::with_capacity(rijen.len());
    for rij in rijen {
        let (y, m, d) = parse_date(woord(rij, datum).get(..10)?).ok()?;
        // One that is set to get no invoice for now.
        if gelijk(rij, "geenfactuur").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        met_dag.push((chrono::NaiveDate::from_ymd_opt(y, m, d)?, rij));
    }
    met_dag.sort_by_key(|(dag, _)| *dag);
    let mut gevonden: Option<Vec<&Value>> = None;
    for (met_verlopen, tot_en_met) in [(true, true), (true, false), (false, true), (false, false)] {
        let keuze: Vec<&Value> = met_dag
            .iter()
            .filter(|(dag, _)| {
                (*dag < tot || tot_en_met && *dag == tot) && (met_verlopen || *dag >= vandaag)
            })
            .map(|(_, rij)| *rij)
            .collect();
        if keuze.len() != aantal {
            continue;
        }
        match &gevonden {
            Some(eerder) if *eerder != keuze => return None,
            _ => gevonden = Some(keuze),
        }
    }
    gevonden
}

/// The lines of invoices or quotes in one table. The account of a line is named when the change read the accounts.
fn regeltabel(alles: &[(String, Value)]) -> Result<Vec<Value>, Halt> {
    let rekeningen: HashMap<u64, String> = stand::nu()
        .map(|stand| stand.lezingen())
        .unwrap_or_default()
        .into_iter()
        .find(|l| l.path == "grootboekrekening/gridtable")
        .map(|l| named_rows(l.json))
        .and_then(|grid| grid.get("data").and_then(Value::as_array).cloned())
        .unwrap_or_default()
        .iter()
        .filter_map(|rij| {
            let id = gelijk(rij, "id")?.as_u64()?;
            let tekst = |naam: &str| gelijk(rij, naam).and_then(scalair).unwrap_or_default();
            Some((id, format!("{} {}", tekst("code"), tekst("omschrijving"))))
        })
        .collect();
    let mut rijen = Vec::new();
    for (van, regels) in alles {
        let regels = named_rows(regels.clone());
        let regels = regels
            .as_array()
            .or_else(|| regels.get("data").and_then(Value::as_array))
            .ok_or_else(|| onleesbaar("de regels"))?;
        for regel in regels {
            let getal = |naam: &str| gelijk(regel, naam).and_then(Value::as_f64);
            let tekst = |naam: &str| gelijk(regel, naam).and_then(scalair);
            let mut wat = tekst("omschrijving").unwrap_or_default();
            if alles.len() > 1 {
                wat = format!("{van}: {wat}");
            }
            if let Some(korting) = getal("korting").filter(|k| *k != 0.0) {
                let perc = gelijk(regel, "kortingisperc").and_then(Value::as_bool) == Some(true);
                wat.push_str(&if perc {
                    format!(" (korting {korting} %)")
                } else {
                    format!(" (korting {})", kaart::bedrag(korting))
                });
            }
            let rekening = gelijk(regel, "grootboekid").and_then(Value::as_u64);
            let rekening = rekening.map_or_else(String::new, |id| {
                rekeningen
                    .get(&id)
                    .cloned()
                    .unwrap_or_else(|| format!("rekening-id {id}"))
            });
            rijen.push(vec![
                kaart::cel(&wat),
                tekst("aantal").unwrap_or_default().replace('.', ","),
                getal("prijsexcl").map(kaart::bedrag).unwrap_or_default(),
                tekst("btw")
                    .or_else(|| tekst("btwcode"))
                    .unwrap_or_default(),
                kaart::cel(&rekening),
            ]);
        }
    }
    let totaal = samen(rijen.len(), "regels", 5);
    Ok(kaart::tabellen(
        &["Regel", "Aantal", "Prijs excl. btw", "Btw", "Rekening"],
        rijen,
        totaal,
    ))
}

/// The field with exactly this name, whatever its capitals.
fn gelijk<'a>(rij: &'a Value, naam: &str) -> Option<&'a Value> {
    rij.as_object()?
        .iter()
        .find(|(veld, waarde)| veld.to_lowercase() == naam && !waarde.is_null())
        .map(|(_, waarde)| waarde)
}

/// The first field of a row whose name has one of these words in it.
fn veld<'a>(rij: &'a Value, namen: &[&str]) -> Option<&'a Value> {
    let velden = rij.as_object()?;
    namen.iter().find_map(|naam| {
        velden
            .iter()
            .find(|(veld, waarde)| {
                let veld = veld.to_lowercase();
                veld.contains(naam) && !veld.ends_with("id") && !waarde.is_null()
            })
            .map(|(_, waarde)| waarde)
    })
}

fn woord(rij: &Value, namen: &[&str]) -> String {
    veld(rij, namen).and_then(scalair).unwrap_or_default()
}

fn dag(rij: &Value, namen: &[&str]) -> String {
    let ruw = woord(rij, namen);
    ruw.get(..10)
        .and_then(|d| parse_date(d).ok())
        .and_then(|(y, m, d)| kaart::datum(&format!("{d:02}-{m:02}-{y}")))
        .unwrap_or(ruw)
}

fn geld(rij: &Value, namen: &[&str]) -> String {
    veld(rij, namen)
        .and_then(Value::as_f64)
        .map(kaart::bedrag)
        .unwrap_or_default()
}

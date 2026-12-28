//! The card the user sees: what a write tool prepared (`Built`), told in the blocks `akkoord` draws
//! (`Deel` in contract.ts). Old and new values stand side by side, nothing is left out without saying so.

use std::collections::HashMap;

use serde_json::{Value, json};

use crate::approvals::{Attachment, Line};
use crate::statement::Statement;
use crate::tools::parse_date;
use crate::write::Built;

/// The limits of the contract.
const MAX_TITEL: usize = 120;
const MAX_ONDER: usize = 200;
const MAX_KORT: usize = 90;
const MAX_CEL: usize = 2_000;
const MAX_VELD: usize = 100_000;
const MAX_VELDEN: usize = 60;
const MAX_RIJEN: usize = 500;
const MAX_DELEN: usize = 40;
const MAX_BYTES: usize = 400_000;

const TE_GROOT: &str = "Deze wijziging is te groot voor één kaart, en EB MCP toont er niet stil een deel van. Splits haar op in kleinere wijzigingen, of doe haar in e-Boekhouden zelf.";
pub const ONHERROEPELIJK: &str = "Dit kan niet worden teruggedraaid.";

pub struct Invoer<'a> {
    pub actie: &'a str,
    pub administratie: &'a str,
    pub built: &'a Built,
    /// What the record has now and loses (`stand::verdwijnt`).
    pub verdwijnt: &'a [(String, String)],
    pub bestand: Option<&'a Attachment>,
    pub afschrift: Option<&'a Statement>,
    pub onherroepelijk: bool,
    /// May stand on one card with others of its kind.
    pub samen: bool,
    /// The names of the relaties the lines only know by id.
    pub namen: &'a HashMap<u64, String>,
    /// Blocks only the card has, such as the list a change in bulk is about.
    pub extra: Vec<Value>,
}

#[derive(Debug)]
pub struct Kaart {
    pub titel: String,
    pub onder: String,
    pub kort: String,
    pub delen: Vec<Value>,
    pub groep: Option<Value>,
}

pub fn maak(invoer: Invoer<'_>) -> Result<Kaart, String> {
    let titel = schoon(&invoer.built.title);
    let mut waarschuwingen = Vec::new();
    if invoer.onherroepelijk {
        waarschuwingen.push(ONHERROEPELIJK.to_owned());
    }
    let mut rijen = Vec::new();
    let mut velden = Vec::new();
    if lengte(&titel) > MAX_TITEL {
        velden.push(json!(["Wat", titel]));
    }
    let lines = &invoer.built.lines;
    let (wat, nr) = onderwerp(lines, &titel);
    let rij = |veld: &str, oud: Option<&str>, nieuw: &str| {
        let toon = |v: &str| waarde(veld, v, invoer.namen);
        let mut rij = json!({"wat": kap(&wat, MAX_CEL), "nr": kap(&nr, MAX_CEL), "veld": kap(&schoon(veld), MAX_CEL), "nieuw": toon(nieuw)});
        if let Some(oud) = oud {
            rij["oud"] = json!(toon(oud));
        }
        rij
    };
    let mut skip = false;
    for (i, line) in lines.iter().enumerate() {
        if std::mem::take(&mut skip) {
            continue;
        }
        let label = line.label.trim();
        if matches!(label, "Let op" | "Gevolg" | "Waarschuwing") {
            // The warnings come first here, above what they are about.
            waarschuwingen.push(zin(&line.value).replace("zoals hierboven", "zoals hieronder"));
            continue;
        }
        if let Some(veld) = label.strip_suffix(" was") {
            if let Some(next) = lines
                .get(i + 1)
                .filter(|next| next.label.trim().strip_suffix(" wordt") == Some(veld))
            {
                rijen.push(rij(veld, Some(&line.value), &next.value));
                skip = true;
                continue;
            }
            // The new value stands further on, with its own old value.
            if lines
                .iter()
                .any(|l| l.label.trim() == veld && l.oud.is_some())
            {
                continue;
            }
        }
        let veld = label.strip_suffix(" wordt");
        if line.oud.is_some() || veld.is_some() {
            let nieuw = line.nieuw.as_deref().unwrap_or(&line.value);
            rijen.push(rij(veld.unwrap_or(label), line.oud.as_deref(), nieuw));
            continue;
        }
        // The number of the upload service says nothing: the file itself is on the card.
        if label == "Upload" && invoer.bestand.is_some() {
            continue;
        }
        velden.push(json!([
            kap(&schoon(label), MAX_CEL),
            waarde(label, &line.value, invoer.namen)
        ]));
    }
    for (veld, oud) in invoer.verdwijnt {
        rijen.push(rij(veld, Some(oud), "vervalt"));
    }

    let mut delen: Vec<Value> = waarschuwingen
        .iter()
        .flat_map(|tekst| stukken(tekst, MAX_CEL))
        .map(|tekst| json!({"soort": "let", "tekst": tekst}))
        .collect();
    delen.extend(
        rijen
            .chunks(MAX_RIJEN)
            .map(|items| json!({"soort": "rijen", "items": items})),
    );
    delen.extend(
        velden
            .chunks(MAX_VELDEN)
            .map(|items| json!({"soort": "velden", "items": items})),
    );
    if let Some(afschrift) = invoer.afschrift {
        delen.extend(afschriftregels(afschrift));
    }
    delen.extend(invoer.extra);
    if let Some(bestand) = invoer.bestand {
        delen.push(json!({"soort": "bestanden", "items": [kap(&format!("{}, {}", schoon(&bestand.name), grootte(bestand.size)), MAX_CEL)]}));
    }
    let te_lang = delen
        .iter()
        .filter(|d| d["soort"] == "velden" || d["soort"] == "rijen")
        .flat_map(teksten)
        .any(|t| lengte(t) > MAX_VELD);
    if delen.is_empty()
        || delen.len() > MAX_DELEN
        || te_lang
        || json!(delen).to_string().len() > MAX_BYTES
    {
        return Err(TE_GROOT.to_owned());
    }

    let aan = lines
        .iter()
        .find(|l| l.label.trim() == "Aan")
        .map(|l| schoon(&l.value))
        .filter(|aan| !aan.is_empty());
    // What does not fit falls off the subject, never off the address.
    let naar = |wat: &str, woord: &str, aan: &str| {
        let aan = format!("{woord}{aan}");
        match MAX_KORT.checked_sub(lengte(&aan)) {
            Some(ruimte) if ruimte >= 20 => format!("{}{aan}", kap(wat, ruimte)),
            _ => format!("{wat}{aan}"),
        }
    };
    let kort = match aan {
        Some(aan) if titel.contains(aan.as_str()) => match titel.split_once(aan.as_str()) {
            Some((wat, _)) if lengte(&titel) > MAX_KORT => naar(wat.trim_end(), " ", &aan),
            _ => titel.clone(),
        },
        // "Factuur F00012 via Peppol versturen naar Studio Noord": the address says more than the name.
        Some(aan) if titel.contains(" naar ") => {
            let wat = titel.split(" naar ").next().unwrap_or_default();
            naar(wat, " naar ", &aan)
        }
        Some(aan) => naar(&titel, ", aan ", &aan),
        None => titel.clone(),
    };
    Ok(Kaart {
        titel: kap(&titel, MAX_TITEL),
        onder: kap(
            &format!("In e-Boekhouden van {}", schoon(invoer.administratie)),
            MAX_ONDER,
        ),
        kort: kap(&kort, MAX_KORT),
        delen,
        groep: invoer
            .samen
            .then(|| groep(invoer.actie, invoer.administratie))
            .flatten(),
    })
}

/// The record a change is about, as each of its rows names it: what it is and its number or name.
fn onderwerp(lines: &[Line], titel: &str) -> (String, String) {
    let eerste = lines
        .first()
        .filter(|l| l.oud.is_none() && !l.label.ends_with(" was") && !l.label.ends_with(" wordt"));
    let Some(eerste) = eerste else {
        return (titel.to_owned(), String::new());
    };
    let nr = schoon(eerste.value.trim_start_matches("nr "));
    if eerste.label != "Mutatie" {
        return (schoon(&eerste.label), nr);
    }
    // A booking is known by what it was for.
    let omschrijving = lines
        .iter()
        .find(|l| l.label == "Omschrijving")
        .map(|l| schoon(l.oud.as_deref().unwrap_or(&l.value)))
        .filter(|o| !o.is_empty() && o != "(leeg)");
    (
        omschrijving.unwrap_or_else(|| "Mutatie".to_owned()),
        format!("mutatie {nr}"),
    )
}

/// What a value looks like on the card: names instead of ids, amounts and dates as people write them. The
/// user's own words stay as they are.
fn waarde(label: &str, value: &str, namen: &HashMap<u64, String>) -> String {
    // An invisible character could turn the text around, or make two texts look the same.
    let value: String = value
        .chars()
        .map(|c| if onzichtbaar(c) { '\u{fffd}' } else { c })
        .collect();
    let value = value.trim();
    if value.is_empty() {
        return "(leeg)".to_owned();
    }
    if let Some(datum) = datum(value) {
        return datum;
    }
    if label.starts_with("Relatie")
        && let Some(id) = value.strip_prefix("id ").and_then(|id| id.parse().ok())
    {
        return naam(id, namen);
    }
    let klein = label.to_lowercase();
    if klein.starts_with("betaling ") {
        // "factuur F0012 van relatie 44: 121,00"
        return match van_relatie(value) {
            Some((voor, id, na)) => bedragen(&format!("{voor}{}{na}", naam(id, namen))),
            None => bedragen(value),
        };
    }
    if klein.starts_with("regel") {
        // Only what stands after the description is EB MCP's own: "2 x Hosting: 10,00 per stuk".
        return match value.rsplit_once(": ") {
            Some((voor, na)) => format!("{voor}: {}", bedragen(na)),
            None => value.to_owned(),
        };
    }
    const BEDRAG: &[&str] = &[
        "bedrag",
        "prijs",
        "totaal",
        "saldo",
        "tarief",
        "waarde",
        "verschil",
        "openstaand",
        "gaat mee",
        "omzet",
        "activa",
        "passiva",
        "afschrijving",
        "factuur ",
        "post ",
        "samen",
    ];
    let bedrag = klein == "btw" || BEDRAG.iter().any(|woord| klein.contains(woord));
    if bedrag && !klein.contains("omschrijving") {
        return bedragen(value);
    }
    value.to_owned()
}

fn naam(id: u64, namen: &HashMap<u64, String>) -> String {
    // The name comes from another read than the change: the number is what the yes is for.
    namen.get(&id).map_or_else(
        || format!("relatie {id}"),
        |naam| format!("{}, relatie {id}", schoon(naam)),
    )
}

/// "… van relatie 44: …" as what stands before the number, the number and what follows.
fn van_relatie(value: &str) -> Option<(&str, u64, &str)> {
    let at = value.rfind("van relatie ")? + "van relatie ".len();
    let rest = &value[at..];
    let end = rest
        .find(|c: char| !c.is_ascii_digit())
        .unwrap_or(rest.len());
    Some((
        &value[..at - "relatie ".len()],
        rest[..end].parse().ok()?,
        &rest[end..],
    ))
}

/// The relaties these lines name by id only.
pub fn relaties(lines: &[Line]) -> Vec<u64> {
    let mut ids: Vec<u64> = lines
        .iter()
        .flat_map(|l| {
            [Some(&l.value), l.oud.as_ref(), l.nieuw.as_ref()]
                .into_iter()
                .flatten()
                .filter_map(|value| {
                    if l.label.starts_with("Relatie") {
                        value.trim().strip_prefix("id ")?.parse().ok()
                    } else if l.label.starts_with("Betaling ") {
                        van_relatie(value).map(|(_, id, _)| id)
                    } else {
                        None
                    }
                })
        })
        .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// "29-12-2026" as "dinsdag 29 december 2026", also with a time after it. `None` for anything else.
pub fn datum(value: &str) -> Option<String> {
    use chrono::Datelike;
    const DAGEN: [&str; 7] = [
        "maandag",
        "dinsdag",
        "woensdag",
        "donderdag",
        "vrijdag",
        "zaterdag",
        "zondag",
    ];
    const MAANDEN: [&str; 12] = [
        "januari",
        "februari",
        "maart",
        "april",
        "mei",
        "juni",
        "juli",
        "augustus",
        "september",
        "oktober",
        "november",
        "december",
    ];
    let (dag, tijd) = match value.split_once(" om ") {
        Some((dag, tijd)) => (dag, Some(tijd)),
        None => (value, None),
    };
    let delen: Vec<&str> = dag.split('-').collect();
    let [d, m, y] = delen[..] else { return None };
    if d.len() != 2 || m.len() != 2 || y.len() != 4 {
        return None;
    }
    let (y, m, d) = parse_date(&format!("{y}-{m}-{d}")).ok()?;
    let datum = chrono::NaiveDate::from_ymd_opt(y, m, d)?;
    let mut out = format!(
        "{} {d} {} {y}",
        DAGEN[datum.weekday().num_days_from_monday() as usize],
        MAANDEN[m as usize - 1]
    );
    if let Some(tijd) = tijd {
        let klok = tijd.len() == 5
            && tijd.as_bytes()[2] == b':'
            && tijd.bytes().filter(u8::is_ascii_digit).count() == 4;
        if !klok {
            return None;
        }
        out.push_str(&format!(", {tijd}"));
    }
    Some(out)
}

/// An amount as people write it: "€ 1.439,90".
pub fn bedrag(value: f64) -> String {
    bedragen(&crate::write::euro(value))
}

/// Every amount in EB MCP's own notation ("-1439,90") as "€ -1.439,90". A percentage, and anything that is not
/// a number with two decimals on its own, stays.
fn bedragen(value: &str) -> String {
    let chars: Vec<char> = value.chars().collect();
    let mut out = String::new();
    let mut i = 0;
    while i < chars.len() {
        let voor = i.checked_sub(1).map(|p| chars[p]);
        let los = voor.is_none_or(|c| !c.is_alphanumeric() && !matches!(c, ',' | '.' | '-' | '/'));
        let start = i + usize::from(chars[i] == '-');
        let mut j = start;
        while j < chars.len() && chars[j].is_ascii_digit() {
            j += 1;
        }
        let heel = j > start && j + 2 < chars.len() && chars[j] == ',';
        let cijfers = heel && chars[j + 1].is_ascii_digit() && chars[j + 2].is_ascii_digit();
        let na = |n: usize| chars.get(j + 3 + n).copied();
        let vrij = na(0).is_none_or(|c| !c.is_alphanumeric() && c != '%')
            && !(matches!(na(0), Some(',' | '.' | '-'))
                && na(1).is_some_and(|c| c.is_ascii_digit()))
            && !(na(0) == Some(' ') && na(1) == Some('%'));
        if los && cijfers && vrij {
            if !out.trim_end().ends_with('€') {
                out.push_str("€ ");
            }
            if start > i {
                out.push('-');
            }
            let heel: Vec<char> = chars[start..j].to_vec();
            for (n, c) in heel.iter().enumerate() {
                if n > 0 && (heel.len() - n).is_multiple_of(3) {
                    out.push('.');
                }
                out.push(*c);
            }
            out.extend(&chars[j..j + 3]);
            i = j + 3;
        } else {
            out.push(chars[i]);
            i += 1;
        }
    }
    out
}

/// The lines of a statement that go in, every one of them: here nobody can untick one afterwards.
fn afschriftregels(afschrift: &Statement) -> Vec<Value> {
    let gekozen = afschrift.chosen();
    let rijen: Vec<Vec<String>> = gekozen
        .iter()
        .map(|r| {
            vec![
                datum(&crate::statement::dutch(r.date)).unwrap_or_default(),
                cel(&r.description),
                bedrag(r.cents as f64 / 100.0),
            ]
        })
        .collect();
    let samen: i64 = gekozen.iter().map(|r| r.cents).sum();
    tabellen(
        &["Datum", "Omschrijving", "Bedrag"],
        rijen,
        vec![
            "Samen".to_owned(),
            format!("{} regels", gekozen.len()),
            bedrag(samen as f64 / 100.0),
        ],
    )
}

/// A table over as many blocks as it needs; the total stands under the last.
pub fn tabellen(kop: &[&str], rijen: Vec<Vec<String>>, totaal: Vec<String>) -> Vec<Value> {
    let blokken = rijen.len().div_ceil(MAX_RIJEN);
    rijen
        .chunks(MAX_RIJEN)
        .enumerate()
        .map(|(i, rijen)| {
            let totaal = if i + 1 == blokken {
                json!([totaal])
            } else {
                json!([])
            };
            json!({"soort": "tabel", "kop": kop, "rijen": rijen, "totaal": totaal})
        })
        .collect()
}

/// One line in a table: what does not fit is counted.
pub fn cel(text: &str) -> String {
    let text = schoon(text);
    let count = lengte(&text);
    if count <= MAX_CEL {
        return text;
    }
    let begin = eerste(&text, MAX_CEL - 60);
    format!(
        "{begin}… (nog {} tekens niet getoond)",
        count - lengte(begin)
    )
}

fn teksten(value: &Value) -> Vec<&str> {
    match value {
        Value::String(text) => vec![text],
        Value::Array(items) => items.iter().flat_map(teksten).collect(),
        Value::Object(fields) => fields.values().flat_map(teksten).collect(),
        _ => Vec::new(),
    }
}

/// How long the contract counts a text: JavaScript's `length`, in which an emoji is two.
pub fn lengte(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The start of a text, at most `max` long.
pub fn eerste(text: &str, max: usize) -> &str {
    let mut over = max;
    for (at, c) in text.char_indices() {
        match over.checked_sub(c.len_utf16()) {
            Some(rest) => over = rest,
            None => return &text[..at],
        }
    }
    text
}

/// A text in pieces of at most `max` long.
fn stukken(mut text: &str, max: usize) -> Vec<String> {
    let mut uit = Vec::new();
    while !text.is_empty() {
        let stuk = eerste(text, max);
        uit.push(stuk.to_owned());
        text = &text[stuk.len()..];
    }
    uit
}

fn onzichtbaar(c: char) -> bool {
    matches!(c, '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

/// On one line: a line break or a control character in a name or a subject must not start a line of its own on
/// the card, and an invisible one must not turn the text around.
pub fn schoon(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || onzichtbaar(c) {
                ' '
            } else {
                c
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn kap(text: &str, max: usize) -> String {
    if lengte(text) <= max {
        return text.to_owned();
    }
    format!("{}…", eerste(text, max - 1).trim_end())
}

fn zin(text: &str) -> String {
    let mut chars = text.trim().chars();
    match chars.next() {
        Some(first) => first.to_uppercase().chain(chars).collect(),
        None => String::new(),
    }
}

fn grootte(bytes: u64) -> String {
    match bytes {
        0..=1023 => format!("{bytes} bytes"),
        1024..=1_048_575 => format!("{} kB", bytes.div_ceil(1024)),
        _ => format!("{:.1} MB", bytes as f64 / 1_048_576.0).replace('.', ","),
    }
}

/// What several changes of one kind are called together on one card ("18 mutaties wijzigen").
fn groep(actie: &str, administratie: &str) -> Option<Value> {
    const MEERVOUD: &[(&str, &str)] = &[
        ("mutatie", "mutaties"),
        ("factuur", "facturen"),
        ("relatie", "relaties"),
        ("offerte", "offertes"),
        ("abonnement", "abonnementen"),
        ("uur", "urenregels"),
        ("project", "projecten"),
        ("activiteit", "activiteiten"),
        ("artikel", "producten"),
        ("grootboekrekening", "grootboekrekeningen"),
        ("kostenplaats", "kostenplaatsen"),
        ("importregel", "importregels"),
        ("vastactief", "vaste activa"),
        ("bankregel_opmerking", "opmerkingen bij bankregels"),
        ("archief", "bestanden in het archief"),
    ];
    let (wat, doen) = actie.rsplit_once('_')?;
    let meervoud = MEERVOUD.iter().find(|(een, _)| *een == wat)?.1;
    Some(json!({
        "sleutel": actie,
        "meer": format!("{meervoud} {doen}"),
        "bij": kap(&schoon(administratie), 80),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::approvals::line;

    fn kaart(lines: Vec<Line>) -> Kaart {
        let built = Built {
            body: Value::Null,
            title: "Mutatie 12 wijzigen".into(),
            lines,
        };
        let namen = HashMap::from([(44, "Bakkerij Jansen (code 10023)".to_owned())]);
        maak(Invoer {
            actie: "mutatie_wijzigen",
            administratie: "Studio\nVoorbeeld",
            built: &built,
            verdwijnt: &[(
                "Betaling 2".into(),
                "factuur F2 van relatie 44: 9,00".into(),
            )],
            bestand: None,
            afschrift: None,
            onherroepelijk: false,
            samen: true,
            namen: &namen,
            extra: Vec::new(),
        })
        .unwrap()
    }

    #[test]
    fn a_change_shows_old_and_new_side_by_side() {
        let kaart = kaart(vec![
            line("Mutatie", "nr 12"),
            line("Soort was", "Geld uitgegeven"),
            line("Soort", "Geld ontvangen").was("Geld uitgegeven"),
            line("Datum", "29-12-2026").was("01-12-2026"),
            line("Omschrijving", "Korting 12,50 van 3,00").was("Hosting"),
            line("Relatie", "id 44"),
            line("Regel 1", "8000 Omzet: 1439,90 (Hoog 21%)").was("8000 Omzet: 100,00 (Hoog 21%)"),
            line("Betaling 1", "factuur F1 van relatie 44: 121,00"),
            line("Naam was", "Oud"),
            line("Naam wordt", "Nieuw"),
            line("Let op", "de bankregel is 5,00"),
        ]);
        assert_eq!(kaart.onder, "In e-Boekhouden van Studio Voorbeeld");
        assert_eq!(
            kaart.groep,
            Some(
                json!({"sleutel": "mutatie_wijzigen", "meer": "mutaties wijzigen", "bij": "Studio Voorbeeld"})
            )
        );
        assert_eq!(
            kaart.delen[0],
            json!({"soort": "let", "tekst": "De bankregel is 5,00"})
        );
        let rij = |veld: &str, oud: &str, nieuw: &str| json!({"wat": "Hosting", "nr": "mutatie 12", "veld": veld, "oud": oud, "nieuw": nieuw});
        assert_eq!(
            kaart.delen[1]["items"],
            json!([
                rij("Soort", "Geld uitgegeven", "Geld ontvangen"),
                rij(
                    "Datum",
                    "dinsdag 1 december 2026",
                    "dinsdag 29 december 2026"
                ),
                // The user's own words are not touched.
                rij("Omschrijving", "Hosting", "Korting 12,50 van 3,00"),
                rij(
                    "Regel 1",
                    "8000 Omzet: € 100,00 (Hoog 21%)",
                    "8000 Omzet: € 1.439,90 (Hoog 21%)"
                ),
                rij("Naam", "Oud", "Nieuw"),
                rij(
                    "Betaling 2",
                    "factuur F2 van Bakkerij Jansen (code 10023), relatie 44: € 9,00",
                    "vervalt"
                ),
            ])
        );
        assert_eq!(
            kaart.delen[2]["items"],
            json!([
                ["Mutatie", "nr 12"],
                ["Relatie", "Bakkerij Jansen (code 10023), relatie 44"],
                [
                    "Betaling 1",
                    "factuur F1 van Bakkerij Jansen (code 10023), relatie 44: € 121,00"
                ],
            ])
        );
    }

    #[test]
    fn an_invisible_character_shows_in_a_value() {
        assert_eq!(
            waarde("Bericht", "a\u{202e}b\nc", &HashMap::new()),
            "a\u{fffd}b\nc"
        );
    }

    #[test]
    fn amounts_and_dates_read_as_people_write_them() {
        for (van, naar) in [
            ("1439,90", "€ 1.439,90"),
            ("-1234567,00", "€ -1.234.567,00"),
            ("21,00%", "21,00%"),
            ("21,00 %", "21,00 %"),
            ("€ 5,00", "€ 5,00"),
            ("3 regels, samen -24,00", "3 regels, samen € -24,00"),
            ("1,234", "1,234"),
            ("F1234,50x", "F1234,50x"),
        ] {
            assert_eq!(bedragen(van), naar);
        }
        assert_eq!(
            datum("29-12-2026 om 08:30").as_deref(),
            Some("dinsdag 29 december 2026, 08:30")
        );
        for geen in [
            "31-02-2026",
            "2026-12-29",
            "1-2-3",
            "29-12-2026 t/m 30-12-2026",
        ] {
            assert_eq!(datum(geen), None, "{geen}");
        }
    }

    #[test]
    fn a_name_cannot_write_a_line_of_its_own() {
        assert_eq!(
            schoon("Re: \r\nAan: \u{202e}iemand\tanders"),
            "Re: Aan: iemand anders"
        );
        let kaart = kaart(vec![
            line("Factuur", "F1\nTotaal: 0,00"),
            line("Kenmerk wordt", "x"),
        ]);
        assert_eq!(kaart.delen[0]["items"][0]["nr"], "F1 Totaal: 0,00");
    }

    #[test]
    fn what_does_not_fit_is_refused_or_counted_and_never_dropped() {
        let built = Built {
            body: Value::Null,
            title: "x".repeat(300),
            lines: (0..130).map(|n| line(&format!("Veld {n}"), "y")).collect(),
        };
        let namen = HashMap::new();
        let invoer = |built| Invoer {
            actie: "relatie_toevoegen",
            administratie: "Studio",
            built,
            verdwijnt: &[],
            bestand: None,
            afschrift: None,
            onherroepelijk: true,
            samen: false,
            namen: &namen,
            extra: Vec::new(),
        };
        let kaart = maak(invoer(&built)).unwrap();
        assert_eq!(kaart.titel.chars().count(), 120);
        assert_eq!(kaart.kort.chars().count(), 90);
        assert_eq!(kaart.delen[0]["tekst"], ONHERROEPELIJK);
        // The contract counts as JavaScript does, and a long subject never pushes the address off.
        let mail = Built {
            body: Value::Null,
            title: format!("Offerte {} mailen naar Klant", "\u{1f600}".repeat(80)),
            lines: vec![line("Aan", "echt.adres@klant.example")],
        };
        let post = maak(invoer(&mail)).unwrap();
        assert!(lengte(&post.titel) <= 120 && lengte(&post.kort) <= 90);
        assert!(post.kort.ends_with(" naar echt.adres@klant.example"));
        let lang = Built {
            body: Value::Null,
            title: format!(
                "Offerte {} mailen naar echt.adres@klant.example",
                "9".repeat(80)
            ),
            lines: vec![line("Aan", "echt.adres@klant.example")],
        };
        let post = maak(invoer(&lang)).unwrap();
        assert!(lengte(&post.kort) <= 90 && post.kort.ends_with(" echt.adres@klant.example"));
        // The whole title and every line are there, over blocks of 60.
        assert_eq!(kaart.delen[1]["items"][0][1].as_str().unwrap().len(), 300);
        let velden: usize = kaart.delen[1..]
            .iter()
            .map(|d| d["items"].as_array().unwrap().len())
            .sum();
        assert_eq!(velden, 131);
        let groot = Built {
            body: Value::Null,
            title: "Groot".into(),
            lines: vec![line("Tekst", "y".repeat(100_001))],
        };
        assert_eq!(maak(invoer(&groot)).unwrap_err(), TE_GROOT);
        assert!(cel(&"z".repeat(5_000)).ends_with("(nog 3060 tekens niet getoond)"));
    }
}

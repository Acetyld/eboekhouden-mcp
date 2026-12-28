//! The proof that the user said yes to exactly this change on exactly this server, as `akkoord` makes it:
//! `<geldig_tot>.<nonce>.<hmac>` (CONTRACT.md of `akkoord`).

use std::collections::HashMap;
use std::sync::Mutex;

use hmac::{Hmac, KeyInit, Mac};
use sha2::{Digest, Sha256};

/// How far ahead a proof may be valid, in seconds.
const VOORUIT: u64 = 120;
/// How long a used nonce is kept after its proof ended, in seconds: until then a repeat is told to be one.
const BEWAREN: u64 = 7 * 24 * 60 * 60;
/// The shortest key, in characters.
const MIN_SLEUTEL: usize = 32;

pub struct Sleutel {
    sleutel: Vec<u8>,
    /// The name of this server in the proof: a proof for another server does not hold here.
    doel: String,
    /// When this server started, in unix seconds. The used nonces live in memory, so of a proof made before the
    /// start (it ends within `VOORUIT` of it) nobody knows whether it was used.
    start: u64,
    /// The nonces used, with the end of their proof.
    gebruikt: Mutex<HashMap<String, u64>>,
}

/// Why a proof does not hold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ongeldig {
    KloptNiet,
    Verlopen,
    /// From before the start of this server, or too long ago: whether it was used is not known.
    VanEerder,
    /// Used before: what that first time did is told there, so here nothing is certain.
    Gebruikt,
}

impl Ongeldig {
    pub fn uitleg(self) -> &'static str {
        match self {
            Self::KloptNiet => {
                "Geweigerd: het bewijs van de goedkeuring klopt niet. Er is niets gewijzigd."
            }
            Self::Verlopen => {
                "Geweigerd: het bewijs van de goedkeuring is verlopen. Er is niets gewijzigd."
            }
            Self::VanEerder => {
                "Niet uitgevoerd: deze goedkeuring is van voor de laatste start van EB MCP. Of zij toen al is uitgevoerd, is niet zeker. Kijk eerst in e-Boekhouden voordat dit opnieuw wordt geprobeerd."
            }
            Self::Gebruikt => {
                "Deze goedkeuring is al een keer gebruikt en is niet opnieuw uitgevoerd. Wat de eerste keer deed, staat in die uitkomst; kijk anders in e-Boekhouden voordat dit opnieuw wordt geprobeerd."
            }
        }
    }
}

impl Sleutel {
    pub fn new(sleutel: &str, doel: &str, nu: u64) -> Result<Self, String> {
        if sleutel.chars().count() < MIN_SLEUTEL {
            return Err(format!(
                "AKKOORD_SLEUTEL is korter dan {MIN_SLEUTEL} tekens"
            ));
        }
        if doel.is_empty() || !doel.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return Err(
                "AKKOORD_DOEL ontbreekt of is geen naam van een server (letters, cijfers en _)"
                    .into(),
            );
        }
        Ok(Self {
            sleutel: sleutel.as_bytes().to_vec(),
            doel: doel.to_owned(),
            start: nu,
            gebruikt: Mutex::default(),
        })
    }

    /// Checks the proof for this change and claims its nonce, in one go and without waiting for anything: of two
    /// calls with the same proof only one gets through.
    pub fn claim(
        &self,
        opdracht: &str,
        vingerafdruk: &str,
        bewijs: &str,
        nu: u64,
    ) -> Result<(), Ongeldig> {
        let mut delen = bewijs.split('.');
        let (Some(tot), Some(nonce), Some(hmac), None) =
            (delen.next(), delen.next(), delen.next(), delen.next())
        else {
            return Err(Ongeldig::KloptNiet);
        };
        let cijfers = !tot.is_empty() && tot.len() <= 12 && tot.bytes().all(|b| b.is_ascii_digit());
        let (Some(kreeg), true, true) = (
            van_hex(hmac),
            cijfers,
            nonce.len() == 32 && van_hex(nonce).is_some(),
        ) else {
            return Err(Ongeldig::KloptNiet);
        };
        let mut mac =
            Hmac::<Sha256>::new_from_slice(&self.sleutel).map_err(|_| Ongeldig::KloptNiet)?;
        for deel in ["akkoord-v1", &self.doel, tot, nonce, vingerafdruk] {
            mac.update(deel.as_bytes());
            mac.update(b"\n");
        }
        mac.update(opdracht.as_bytes());
        // Compares in constant time.
        mac.verify_slice(&kreeg).map_err(|_| Ongeldig::KloptNiet)?;
        let tot: u64 = tot.parse().map_err(|_| Ongeldig::KloptNiet)?;
        let nonce = nonce.to_ascii_lowercase();
        let mut gebruikt = self.gebruikt.lock().unwrap_or_else(|e| e.into_inner());
        gebruikt.retain(|_, tot| *tot + BEWAREN >= nu);
        // Whether it was used comes first: an ended proof may have carried out its change in time.
        if gebruikt.contains_key(&nonce) {
            return Err(Ongeldig::Gebruikt);
        }
        if tot <= self.start + VOORUIT || tot + BEWAREN < nu {
            return Err(Ongeldig::VanEerder);
        }
        if tot <= nu || tot > nu + VOORUIT {
            return Err(Ongeldig::Verlopen);
        }
        gebruikt.insert(nonce, tot);
        Ok(())
    }
}

fn van_hex(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if bytes.is_empty()
        || !bytes.len().is_multiple_of(2)
        || !bytes.iter().all(u8::is_ascii_hexdigit)
    {
        return None;
    }
    (0..bytes.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&text[i..i + 2], 16).ok())
        .collect()
}

fn naar_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn sha256(bytes: &[u8]) -> String {
    naar_hex(&Sha256::digest(bytes))
}

/// A proof as `akkoord` makes it (`bewijs` in contract.ts), for the tests.
#[cfg(test)]
pub fn maak(
    sleutel: &str,
    doel: &str,
    vingerafdruk: &str,
    opdracht: &str,
    tot: u64,
    nonce: &str,
) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(sleutel.as_bytes()).unwrap();
    mac.update(
        format!("akkoord-v1\n{doel}\n{tot}\n{nonce}\n{vingerafdruk}\n{opdracht}").as_bytes(),
    );
    format!("{tot}.{nonce}.{}", naar_hex(&mac.finalize().into_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLEUTEL: &str = "0123456789abcdef0123456789abcdef";
    const NONCE: &str = "00112233445566778899aabbccddeeff";

    #[test]
    fn a_proof_holds_once_for_one_change_on_one_server() {
        let nu = 1_000_000;
        let server = Sleutel::new(SLEUTEL, "eboekhouden", nu - 500).unwrap();
        let tot = nu + 110;
        let goed = maak(SLEUTEL, "eboekhouden", "aa", "{}", tot, NONCE);
        for (wat, opdracht, afdruk, bewijs) in [
            ("another change", "{ }", "aa", goed.clone()),
            ("another fingerprint", "{}", "ab", goed.clone()),
            (
                "another server",
                "{}",
                "aa",
                maak(SLEUTEL, "outlook_mail", "aa", "{}", tot, NONCE),
            ),
            (
                "another key",
                "{}",
                "aa",
                maak(
                    &SLEUTEL.replace('0', "1"),
                    "eboekhouden",
                    "aa",
                    "{}",
                    tot,
                    NONCE,
                ),
            ),
            (
                "a later end",
                "{}",
                "aa",
                goed.replacen(&tot.to_string(), &(tot + 1).to_string(), 1),
            ),
            ("nothing", "{}", "aa", String::new()),
            ("no signature", "{}", "aa", format!("{tot}.{NONCE}.")),
            ("a part too many", "{}", "aa", format!("{goed}.00")),
        ] {
            assert_eq!(
                server.claim(opdracht, afdruk, &bewijs, nu),
                Err(Ongeldig::KloptNiet),
                "{wat}"
            );
        }
        // None of those used the proof up.
        assert_eq!(server.claim("{}", "aa", &goed, nu), Ok(()));
        assert_eq!(
            server.claim("{}", "aa", &goed, nu + 1),
            Err(Ongeldig::Gebruikt)
        );
        assert_eq!(
            server.claim("{}", "aa", &goed, tot + 60),
            Err(Ongeldig::Gebruikt),
            "it ended, and it was used"
        );
    }

    #[test]
    fn a_proof_lasts_two_minutes_at_most_and_not_over_a_restart() {
        let nu = 1_000_000;
        let bewijs = |tot| maak(SLEUTEL, "eboekhouden", "aa", "{}", tot, NONCE);
        let server = Sleutel::new(SLEUTEL, "eboekhouden", nu - 500).unwrap();
        for tot in [nu - 1, nu, nu + 121] {
            assert_eq!(
                server.claim("{}", "aa", &bewijs(tot), nu),
                Err(Ongeldig::Verlopen),
                "{tot}"
            );
        }
        // Started just now: this proof may have been used on the server that stopped.
        let nieuw = Sleutel::new(SLEUTEL, "eboekhouden", nu).unwrap();
        assert_eq!(
            nieuw.claim("{}", "aa", &bewijs(nu + 110), nu + 1),
            Err(Ongeldig::VanEerder)
        );
        // One made after the start holds: akkoord lets a proof end 110 seconds after it is made.
        assert_eq!(
            nieuw.claim("{}", "aa", &bewijs(nu + 11 + 110), nu + 11),
            Ok(())
        );
    }

    #[test]
    fn the_key_and_the_name_must_be_set_well() {
        assert!(Sleutel::new("kort", "eboekhouden", 0).is_err());
        assert!(Sleutel::new(SLEUTEL, "", 0).is_err());
        assert!(Sleutel::new(SLEUTEL, "een\nregel", 0).is_err());
    }

    /// The same values through `bewijs` of contract.ts and Node's own crypto give this signature.
    #[test]
    fn the_signature_is_the_one_akkoord_makes() {
        assert_eq!(
            maak(
                SLEUTEL,
                "eboekhouden",
                &"a".repeat(64),
                "{\"actie\":\"é\"}",
                1_800_000_000,
                NONCE
            ),
            "1800000000.00112233445566778899aabbccddeeff.e60f6c322b6b2d9e30db99744fb4b181db78b68aecb36669571d2250a85efd71"
        );
    }
}

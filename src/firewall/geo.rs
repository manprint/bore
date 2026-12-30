//! Which country an address belongs to.

use std::fmt;
use std::net::IpAddr;

use maxminddb::{PathElement, Reader};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A country (ISO 3166-1) or a continent, as two capital letters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct Code([u8; 2]);

impl Code {
    pub(super) fn new(text: &str) -> Option<Self> {
        match text.as_bytes() {
            [a, b] if a.is_ascii_alphabetic() && b.is_ascii_alphabetic() => {
                Some(Code([a.to_ascii_uppercase(), b.to_ascii_uppercase()]))
            }
            _ => None,
        }
    }

    pub(crate) fn as_str(&self) -> &str {
        std::str::from_utf8(&self.0).unwrap_or("??")
    }

    /// The country a file names.
    pub(crate) fn country(text: &str) -> Result<Self, String> {
        let hint = match text.to_ascii_uppercase().as_str() {
            "UK" => "; the United Kingdom is country:GB",
            "EU" => "; for the continent write continent:EU",
            "EL" => "; Greece is country:GR",
            _ => "",
        };
        Code::new(text)
            .filter(|code| listed(COUNTRIES, *code))
            .ok_or_else(|| {
                format!(
                    "'country:{text}' is not a country code: use two letters of \
                     ISO 3166-1, as in country:IT{hint}"
                )
            })
    }

    /// The continent a file names.
    pub(crate) fn continent(text: &str) -> Result<Self, String> {
        Code::new(text)
            .filter(|code| listed(CONTINENTS, *code))
            .ok_or_else(|| {
                format!("'continent:{text}' is not a continent: use one of {CONTINENTS}")
            })
    }
}

impl Serialize for Code {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for Code {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let text = String::deserialize(deserializer)?;
        Code::new(&text).ok_or_else(|| serde::de::Error::custom("not a two-letter code"))
    }
}

impl fmt::Display for Code {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn listed(codes: &str, code: Code) -> bool {
    codes.split(' ').any(|known| known == code.as_str())
}

const CONTINENTS: &str = "AF AN AS EU NA OC SA";

/// ISO 3166-1 alpha-2, plus Kosovo (`XK`), which the databases use.
const COUNTRIES: &str = "AD AE AF AG AI AL AM AO AQ AR AS AT AU AW AX AZ BA BB BD BE BF BG BH BI \
BJ BL BM BN BO BQ BR BS BT BV BW BY BZ CA CC CD CF CG CH CI CK CL CM CN CO CR CU CV CW CX CY CZ DE \
DJ DK DM DO DZ EC EE EG EH ER ES ET FI FJ FK FM FO FR GA GB GD GE GF GG GH GI GL GM GN GP GQ GR GS \
GT GU GW GY HK HM HN HR HT HU ID IE IL IM IN IO IQ IR IS IT JE JM JO JP KE KG KH KI KM KN KP KR KW \
KY KZ LA LB LC LI LK LR LS LT LU LV LY MA MC MD ME MF MG MH MK ML MM MN MO MP MQ MR MS MT MU MV MW \
MX MY MZ NA NC NE NF NG NI NL NO NP NR NU NZ OM PA PE PF PG PH PK PL PM PN PR PS PT PW PY QA RE RO \
RS RU RW SA SB SC SD SE SG SH SI SJ SK SL SM SN SO SR SS ST SV SX SY SZ TC TD TF TG TH TJ TK TL TM \
TN TO TR TT TV TW TZ UA UG UM US UY UZ VA VC VE VG VI VN VU WF WS XK YE YT ZA ZM ZW";

/// Where an address is, as far as the database knows.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Place {
    pub(crate) country: Option<Code>,
    pub(crate) continent: Option<Code>,
}

/// A country database in the MaxMind DB format: DB-IP Lite, GeoLite2, or any
/// other with `country.iso_code` in it.
pub(crate) struct CountryDb {
    reader: Reader<Vec<u8>>,
}

impl CountryDb {
    pub(crate) fn new(bytes: Vec<u8>) -> Result<Self, String> {
        let reader =
            Reader::from_source(bytes).map_err(|err| format!("not a country database: {err}"))?;
        let kind = reader.metadata().database_type.to_ascii_lowercase();
        if !["country", "city", "enterprise"]
            .iter()
            .any(|known| kind.contains(known))
        {
            return Err(format!(
                "not a country database: it says it is '{}'",
                reader.metadata().database_type
            ));
        }
        // A truncated file still has its metadata only if the cut is in the
        // middle; the tree then points past the end.
        reader
            .verify()
            .map_err(|err| format!("the country database is damaged: {err}"))?;
        Ok(CountryDb { reader })
    }

    pub(crate) fn locate(&self, ip: IpAddr) -> Place {
        let Ok(found) = self.reader.lookup(ip.to_canonical()) else {
            return Place::default();
        };
        let code = |owner, field| {
            let path = [PathElement::Key(owner), PathElement::Key(field)];
            found
                .decode_path::<&str>(&path)
                .ok()
                .flatten()
                .and_then(Code::new)
        };
        Place {
            country: code("country", "iso_code"),
            continent: code("continent", "code"),
        }
    }

    /// Who made it, as the file says.
    pub(crate) fn kind(&self) -> &str {
        &self.reader.metadata().database_type
    }

    /// When it was made, in seconds since 1970.
    pub(crate) fn built(&self) -> u64 {
        self.reader.metadata().build_epoch
    }
}

impl fmt::Debug for CountryDb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "CountryDb({})", self.kind())
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_db::{build, country_db};
    use super::*;

    const PLACES: &[(&str, u8, &str, &str)] = &[
        ("203.0.0.0", 8, "IT", "EU"),
        ("203.0.0.0", 16, "ES", "EU"),
        ("203.0.113.173", 32, "FR", "EU"),
        ("2001:db8::", 32, "US", "NA"),
    ];

    fn place(db: &CountryDb, ip: &str) -> String {
        let place = db.locate(ip.parse().unwrap());
        let text = |code: Option<Code>| code.map_or("-".into(), |code| code.to_string());
        format!("{}/{}", text(place.country), text(place.continent))
    }

    #[test]
    fn an_address_is_where_the_most_specific_network_says() {
        let db = CountryDb::new(country_db(PLACES)).unwrap();
        for (ip, expected) in [
            ("203.1.2.3", "IT/EU"),
            ("203.0.0.0", "ES/EU"),
            ("203.0.113.172", "ES/EU"),
            ("203.0.113.173", "FR/EU"),
            ("::ffff:203.0.113.173", "FR/EU"),
            ("203.0.113.174", "ES/EU"),
            ("204.0.0.0", "-/-"),
            ("10.0.0.1", "-/-"),
            ("2001:db8:1::1", "US/NA"),
            ("2001:db9::", "-/-"),
        ] {
            assert_eq!(place(&db, ip), expected, "{ip}");
        }
        assert_eq!(db.kind(), "Test-Country");
        assert_eq!(db.built(), 1_796_000_000);
    }

    #[test]
    fn a_file_that_is_not_a_country_database_is_refused() {
        for bad in [Vec::new(), b"hello".to_vec(), vec![0; 4096]] {
            let err = CountryDb::new(bad).unwrap_err();
            assert!(err.starts_with("not a country database"), "{err}");
        }
        let err = CountryDb::new(build("GeoLite2-ASN", 0, PLACES)).unwrap_err();
        assert!(err.contains("GeoLite2-ASN"), "{err}");
        for known in ["DBIP-Country-Lite", "GeoLite2-Country", "GeoLite2-City"] {
            CountryDb::new(build(known, 0, PLACES)).unwrap();
        }
    }

    /// A half-written download must be refused, not half work.
    #[test]
    fn a_damaged_database_never_panics() {
        let good = country_db(PLACES);
        for length in 0..good.len() {
            assert!(CountryDb::new(good[..length].to_vec()).is_err(), "{length}");
            // The end alone keeps the metadata.
            if length > 0 {
                if let Ok(db) = CountryDb::new(good[length..].to_vec()) {
                    place(&db, "203.0.113.173");
                }
            }
        }
        let mut random = fastrand::Rng::with_seed(0xdb);
        for _ in 0..4000 {
            let mut bytes = good.clone();
            for _ in 0..random.usize(1..4) {
                let at = random.usize(..bytes.len());
                bytes[at] = random.u8(..);
            }
            if let Ok(db) = CountryDb::new(bytes) {
                for ip in ["203.0.113.173", "1.1.1.1", "2001:db8::1", "::"] {
                    place(&db, ip);
                }
            }
        }
    }

    #[test]
    fn countries_and_continents_are_checked_by_name() {
        for (text, code) in [("IT", "IT"), ("it", "IT"), ("Es", "ES"), ("xk", "XK")] {
            assert_eq!(Code::country(text).unwrap().as_str(), code);
        }
        for bad in ["", "I", "ITA", "Italia", "XX", "ZZ", "I1", "ì", " IT", "39"] {
            let err = Code::country(bad).expect_err(bad);
            assert!(err.contains(&format!("'country:{bad}'")), "{err}");
        }
        for (wrong, hint) in [
            ("UK", "country:GB"),
            ("EU", "continent:EU"),
            ("el", "country:GR"),
        ] {
            let err = Code::country(wrong).unwrap_err();
            assert!(err.contains(hint), "{err}");
        }
        assert_eq!(Code::continent("eu").unwrap().as_str(), "EU");
        for bad in ["IT", "XX", "", "Europe"] {
            assert!(Code::continent(bad).is_err(), "{bad}");
        }
        assert_eq!(COUNTRIES.split(' ').count(), 250);
        assert!(COUNTRIES.split(' ').all(|code| Code::country(code).is_ok()));
    }
}

//! Time zones as people look for them: by city, country or everyday name, not by IANA name.
//!
//! Builds the rows of a time zone picker and ranks them against what someone types. The rows carry
//! IANA names as their IDs, so a choice can go to the server as it is.

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use jiff::Timestamp;
use jiff::tz::{self, TimeZone};
use rune_kit::ComboboxOption;

/// ID of the row that clears the time zone. No IANA name is empty.
pub const NONE: &str = "";

/// First parts of the IANA names that belong to a place. Others, such as `Etc/GMT+5` and
/// `US/Eastern`, are old or technical names for the same zones.
const REGIONS: [&str; 10] = ["Africa", "America", "Antarctica", "Arctic", "Asia", "Atlantic", "Australia", "Europe", "Indian", "Pacific"];

/// Old IANA names that the database keeps beside a newer name for the same city. They stay out of
/// the picker, and [`ALIASES`] finds the newer name by the old one.
const RETIRED: [&str; 16] = [
    "America/Godthab",
    "Asia/Ashkhabad",
    "Asia/Calcutta",
    "Asia/Chungking",
    "Asia/Dacca",
    "Asia/Istanbul",
    "Asia/Katmandu",
    "Asia/Macao",
    "Asia/Rangoon",
    "Asia/Saigon",
    "Asia/Thimbu",
    "Asia/Ujung_Pandang",
    "Asia/Ulan_Bator",
    "Atlantic/Faeroe",
    "Europe/Kiev",
    "Europe/Nicosia",
];

/// The country of each zone, from the time zone database. It's part of the app because Windows has
/// no copy. Each line is an IANA name, a tab and a country. Lines that start with `#` are comments.
const COUNTRIES: &str = include_str!("zone_countries.tsv");

/// Words that find a zone besides its city and [`COUNTRIES`]: large cities without a zone of their
/// own, other names for a country, spellings without accents, everyday names and abbreviations.
const ALIASES: [(&str, &str); 40] = [
    ("America/New_York", "Eastern Time EST EDT ET USA Boston Washington Miami Atlanta Philadelphia"),
    ("America/Chicago", "Central Time CST CDT CT USA Dallas Houston Austin Minneapolis"),
    ("America/Denver", "Mountain Time MST MDT MT USA Salt Lake City"),
    ("America/Phoenix", "Arizona MST USA"),
    ("America/Los_Angeles", "Pacific Time PST PDT PT USA San Francisco Seattle Portland San Diego Las Vegas"),
    ("America/Anchorage", "Alaska AKST AKDT USA"),
    ("Pacific/Honolulu", "Hawaii HST USA"),
    ("America/Toronto", "Eastern Time EST EDT Canada Ottawa Montreal"),
    ("America/Vancouver", "Pacific Time PST PDT Canada"),
    ("America/Halifax", "Atlantic Time AST ADT Canada"),
    ("America/Sao_Paulo", "São Paulo Brazil Brasil Rio de Janeiro BRT"),
    ("America/Argentina/Buenos_Aires", "Argentina ART"),
    ("America/Bogota", "Bogotá Colombia"),
    ("America/Mexico_City", "México CST"),
    ("America/Nuuk", "Godthab Greenland"),
    ("Europe/London", "UK United Kingdom England Scotland Wales Britain GMT BST Manchester Edinburgh"),
    ("Europe/Dublin", "Ireland GMT"),
    ("Europe/Paris", "France CET CEST Lyon"),
    ("Europe/Berlin", "Germany Deutschland CET CEST Munich Hamburg Frankfurt"),
    ("Europe/Madrid", "Spain CET CEST Barcelona"),
    ("Europe/Rome", "Italy CET CEST Milan"),
    ("Europe/Amsterdam", "Netherlands CET CEST"),
    ("Europe/Zurich", "Zürich Switzerland CET CEST Geneva"),
    ("Europe/Kyiv", "Kiev Ukraine EET EEST"),
    ("Europe/Istanbul", "Turkey Türkiye"),
    ("Africa/Johannesburg", "South Africa SAST Cape Town"),
    ("Africa/Abidjan", "Ivory Coast Cote d'Ivoire"),
    ("Europe/Mariehamn", "Aland"),
    ("Africa/Lagos", "Nigeria WAT Abuja"),
    ("Asia/Dubai", "UAE Emirates GST Abu Dhabi"),
    ("Asia/Kolkata", "India IST Calcutta Mumbai Delhi Bangalore Bengaluru Chennai Hyderabad Pune"),
    ("Asia/Kathmandu", "Nepal Katmandu"),
    ("Asia/Dhaka", "Bangladesh Dacca"),
    ("Asia/Yangon", "Myanmar Burma Rangoon"),
    ("Asia/Ho_Chi_Minh", "Vietnam Saigon Hanoi"),
    ("Asia/Shanghai", "China Beijing Shenzhen Guangzhou CST"),
    ("Asia/Tokyo", "Japan JST Osaka Kyoto"),
    ("Asia/Seoul", "South Korea KST"),
    ("Australia/Sydney", "AEST AEDT Canberra New South Wales"),
    ("Pacific/Auckland", "New Zealand NZST NZDT Wellington"),
];

/// The place a zone is named after: `New York` for `America/New_York`.
#[must_use]
pub fn city(iana: &str) -> String {
    iana.rsplit('/').next().unwrap_or(iana).replace('_', " ")
}

/// The parts of a zone's name before its city: `America` for `America/New_York`, and `America,
/// Argentina` for `America/Argentina/Salta`. Empty for a name with one part, such as `UTC`.
#[must_use]
pub fn region(iana: &str) -> String {
    iana.rsplit_once('/').map(|(region, _)| region.replace('/', ", ").replace('_', " ")).unwrap_or_default()
}

/// How far `zone` is from UTC at `now`, such as `GMT-5`, `GMT+5:30` or `GMT`.
#[must_use]
pub fn offset(zone: &TimeZone, now: Timestamp) -> String {
    let minutes = zone.to_offset(now).seconds() / 60;
    let sign = if minutes < 0 { '-' } else { '+' };
    match (minutes.abs() / 60, minutes.abs() % 60) {
        (0, 0) => "GMT".into(),
        (hours, 0) => format!("GMT{sign}{hours}"),
        (hours, rest) => format!("GMT{sign}{hours}:{rest:02}"),
    }
}

/// Reads [`COUNTRIES`] into a map from a zone's IANA name to its country.
///
/// The map borrows its text from the app itself, which is what `'static` means here.
fn countries() -> HashMap<&'static str, &'static str> {
    COUNTRIES.lines().filter(|line| !line.starts_with('#')).filter_map(|line| line.split_once('\t')).collect()
}

/// The rows of a time zone picker: no zone, then `system` (this computer's), then every place by
/// name.
///
/// `current` is the zone already chosen. It's always in the list, even under an old name.
#[must_use]
pub fn options(current: Option<&str>, system: Option<&str>) -> Rc<[ComboboxOption]> {
    let names = tz::db().available().map(|name| name.as_str().to_owned()).collect::<Vec<_>>();
    options_from(names.iter().map(String::as_str), current, system)
}

/// Builds [`options`] from `names`, so tests don't depend on the computer's database.
fn options_from<'a>(names: impl Iterator<Item = &'a str>, current: Option<&'a str>, system: Option<&'a str>) -> Rc<[ComboboxOption]> {
    // `keep` borrows `current` and `system`. Both are `Copy`, so they stay usable below.
    let keep = |name: &str| Some(name) == current || Some(name) == system;
    // Keyed by city then region, which sorts the list and leaves one row for each place.
    let mut places: BTreeMap<(String, String), &str> = BTreeMap::new();
    for name in names.chain(current).chain(system) {
        let (first, nested) = name.split_once('/').unwrap_or((name, ""));
        let listed = name == "UTC" || (REGIONS.contains(&first) && !nested.is_empty() && !RETIRED.contains(&name));
        if !listed && !keep(name) {
            continue;
        }
        // `entry` finds or adds the row in one lookup and returns a mutable reference to its value.
        let place = places.entry((city(name), first.to_owned())).or_insert(name);
        // `America/Louisville` is an older name for `America/Kentucky/Louisville`.
        if keep(name) || (!keep(place) && name.len() > place.len()) {
            *place = name;
        }
    }
    let countries = countries();
    let option = |name: &str| {
        let country = countries.get(name).copied().unwrap_or_default();
        let aliases = ALIASES.iter().find(|(zone, _)| *zone == name).map_or("", |(_, words)| words);
        // The picker draws its own rows, so `detail` only holds the words that search looks in.
        ComboboxOption::new(name, city(name)).detail(format!("{} {country} {aliases}", region(name)))
    };
    let none = ComboboxOption::new(NONE, "No time zone").detail("None Not set Clear");
    let rest = places.values().copied().filter(|&name| Some(name) != system);
    std::iter::once(none).chain(system.map(option)).chain(rest.map(option)).collect()
}

/// Finds the rows for what someone typed, best first, as indices into `options`.
///
/// Each word of `query` must start a word of the row. Whole words come before starts of words, so
/// `india` finds India before Indianapolis, and a city comes before a country, an abbreviation or a
/// region. An empty query lists every row.
#[must_use]
pub fn search(options: &[ComboboxOption], query: &str) -> Vec<usize> {
    let wanted = words(query);
    if wanted.is_empty() {
        return (0..options.len()).collect();
    }
    let typed = wanted.join(" ");
    // Iterators do nothing until `collect` asks them for items. `filter_map` drops the `None`s.
    let mut found = options
        .iter()
        .enumerate()
        .filter_map(|(index, option)| {
            let city = words(&option.label);
            let other = words(&option.detail);
            let starts = |list: &[String], word: &str| list.iter().any(|have| have.starts_with(word));
            if !wanted.iter().all(|word| starts(&city, word) || starts(&other, word)) {
                return None;
            }
            let rank = if wanted.iter().all(|word| city.contains(word)) {
                0
            } else if wanted.iter().all(|word| city.contains(word) || other.contains(word)) {
                1
            } else if city.join(" ").starts_with(&typed) {
                2
            } else if wanted.iter().all(|word| starts(&city, word)) {
                3
            } else {
                4
            };
            Some((rank, index))
        })
        .collect::<Vec<_>>();
    // Rows of one rank keep the order of the list, because the index breaks the tie.
    found.sort_unstable();
    found.into_iter().map(|(_, index)| index).collect()
}

/// Splits text into lowercase words, so `america/new_york` and `New York` match alike.
fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty()).map(str::to_lowercase).collect()
}

#[cfg(test)]
mod tests {
    //! Unit tests for the rows of the time zone picker and for searching them.

    use super::*;

    /// A small database with old, technical and nested names among the usual ones.
    const NAMES: [&str; 16] = [
        "America/Chicago",
        "America/Indiana/Indianapolis",
        "America/Kentucky/Louisville",
        "America/Louisville",
        "America/New_York",
        "Asia/Calcutta",
        "Asia/Istanbul",
        "Asia/Kolkata",
        "Etc/GMT+5",
        "Europe/Istanbul",
        "Europe/London",
        "GB",
        "US/Eastern",
        "UTC",
        "Australia/Sydney",
        "posix/Europe/London",
    ];

    /// Lists the IDs of the rows built from [`NAMES`].
    fn ids(current: Option<&str>, system: Option<&str>) -> Vec<String> {
        options_from(NAMES.into_iter(), current, system).iter().map(|option| option.id.clone()).collect()
    }

    /// Searches the rows built from [`NAMES`] and lists the IDs found.
    fn find(query: &str) -> Vec<String> {
        let options = options_from(NAMES.into_iter(), None, None);
        search(&options, query).into_iter().map(|index| options[index].id.clone()).collect()
    }

    /// Checks that each place has one row, in order, without old or technical names.
    #[test]
    fn each_place_is_listed_once() {
        let want = [
            NONE,
            "America/Chicago",
            "America/Indiana/Indianapolis",
            "Europe/Istanbul",
            "Asia/Kolkata",
            "Europe/London",
            "America/Kentucky/Louisville",
            "America/New_York",
            "Australia/Sydney",
            "UTC",
        ];
        assert_eq!(ids(None, None), want);
    }

    /// Checks that this computer's zone leads the list and that a zone chosen under an old name stays.
    #[test]
    fn the_system_zone_leads_and_the_current_zone_stays() {
        let rows = ids(Some("America/Louisville"), Some("Europe/London"));
        assert_eq!(rows[..2], [NONE, "Europe/London"]);
        assert_eq!(rows.iter().filter(|id| *id == "Europe/London").count(), 1);
        assert!(rows.iter().any(|id| id == "America/Louisville"));
        assert!(!rows.iter().any(|id| id == "America/Kentucky/Louisville"));
        assert!(ids(Some("US/Eastern"), None).iter().any(|id| id == "US/Eastern"));
    }

    /// Checks searches by city, IANA name, country, abbreviation and a name that's no longer used.
    #[test]
    fn people_find_a_zone_by_the_words_they_use() {
        for (query, want) in [
            ("new y", "America/New_York"),
            ("america/new_york", "America/New_York"),
            ("eastern", "America/New_York"),
            ("boston", "America/New_York"),
            ("India", "Asia/Kolkata"),
            ("calcutta", "Asia/Kolkata"),
            ("uk", "Europe/London"),
            ("utc", "UTC"),
        ] {
            assert_eq!(find(query).first().map(String::as_str), Some(want), "{query:?}");
        }
        assert_eq!(find("ist"), ["Asia/Kolkata", "Europe/Istanbul"], "a whole word comes before the start of one");
        assert_eq!(find("india"), ["Asia/Kolkata", "America/Indiana/Indianapolis"]);
        assert_eq!(find("indiana"), ["America/Indiana/Indianapolis"]);
        assert_eq!(find("zzz"), Vec::<String>::new());
        assert_eq!(find(" ").len(), 10);
    }

    /// Checks that every zone in the country table is found by its country, not only those with
    /// hand-picked words.
    #[test]
    fn every_country_finds_its_zones() {
        let countries = countries();
        assert!(countries.len() > 400, "the table has every zone with a country");
        assert_eq!(countries.get("Asia/Karachi"), Some(&"Pakistan"));
        let options = options_from(countries.keys().copied(), None, None);
        for option in options.iter().filter(|option| option.id != NONE) {
            let country = countries[option.id.as_str()];
            let found = search(&options, country);
            assert!(found.iter().any(|&index| options[index].id == option.id), "{country:?} finds {}", option.id);
        }
    }

    /// Checks whole-hour, part-hour and zero offsets.
    #[test]
    fn offsets_are_short() {
        let winter: Timestamp = "2026-12-19T12:00:00Z".parse().unwrap();
        for (zone, want) in [("America/New_York", "GMT-5"), ("Asia/Kolkata", "GMT+5:30"), ("Europe/London", "GMT")] {
            assert_eq!(offset(&TimeZone::get(zone).unwrap(), winter), want);
        }
    }

    /// Checks names with one, two and three parts.
    #[test]
    fn names_split_into_city_and_region() {
        assert_eq!((city("America/New_York"), region("America/New_York")), ("New York".into(), "America".into()));
        assert_eq!(region("America/Argentina/Salta"), "America, Argentina");
        assert_eq!((city("UTC"), region("UTC")), ("UTC".into(), String::new()));
    }
}

//! Titles that are not in the library yet, and asking for them, through the Jellyfin Enhanced
//! plugin's Seerr endpoints (`/JellyfinEnhanced/jellyseerr/…`). The plugin takes an ordinary
//! Jellyfin sign-in and maps the user to their Seerr user, so the television holds no Seerr address
//! or key.
//!
//! These are the plugin's internal endpoints and can change with its updates, so **every call to
//! them is in this module**. [`run`] is the one entrance: it blocks, so it runs off the loop.
//!
//! Artwork is TMDB's own, as the plugin's web page loads it: a card's picture is a
//! [`POSTER_PREFIX`] path, which the artwork fetch sends to `image.tmdb.org` with no credential.
use serde::Deserialize;
use serde_json::{json, Value};

use super::signed_in::{RequestError, SignedIn};
use crate::catalog::ServerId;
use crate::http::Method;

const BASE: &str = "/JellyfinEnhanced/jellyseerr";

/// A picture path naming a TMDB file, as `catalog::Client::fetch_built_outcome` recognises it.
pub(crate) const POSTER_PREFIX: &str = "/tmdb-image/";

/// How far a title is from being watchable.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Availability {
    /// Nobody has asked for it.
    #[default]
    Missing,
    Requested,
    Downloading,
    Partial,
    Available,
}

impl Availability {
    pub(crate) fn ordinal(self) -> u32 {
        self as u32
    }
    /// Whether asking for it again would do nothing.
    pub(crate) fn settled(self) -> bool {
        matches!(self, Self::Requested | Self::Downloading | Self::Available)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Title {
    pub tmdb: i64,
    pub show: bool,
    pub name: String,
    pub year: String,
    pub overview: String,
    /// A [`POSTER_PREFIX`] path, empty when TMDB has no poster.
    pub poster: String,
    pub availability: Availability,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Season {
    pub number: i64,
    pub episodes: i64,
    pub availability: Availability,
}

/// The five shelves of the Discover page. `None`: that read failed.
#[derive(Clone, Debug, Default)]
pub(crate) struct Shelves {
    pub trending: Option<Vec<Title>>,
    pub movies: Option<Vec<Title>>,
    pub shows: Option<Vec<Title>>,
    pub upcoming_movies: Option<Vec<Title>>,
    pub upcoming_shows: Option<Vec<Title>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Ask {
    Browse,
    Search(String),
    /// A show's seasons.
    Seasons(i64),
    Movie(i64),
    Show { tmdb: i64, seasons: Vec<i64> },
}

/// Why Seerr cannot be used at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Unusable {
    /// No plugin, or Seerr is not set up in it.
    NotSetUp,
    /// Seerr has no user for this Jellyfin user, or blocks them.
    NoAccount,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Sent,
    /// Seerr already had it.
    Already,
    /// Refused: a quota or a permission.
    Refused,
    Failed,
}

#[derive(Clone, Debug)]
pub(crate) enum Answer {
    Unusable(Unusable),
    Shelves(Shelves),
    Found { query: String, titles: Option<Vec<Title>> },
    Seasons { tmdb: i64, seasons: Option<Vec<Season>> },
    Requested { tmdb: i64, outcome: Outcome },
}

#[derive(Deserialize)]
struct Page {
    #[serde(default)]
    results: Vec<Value>,
}

fn text<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn number(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(Value::as_i64).unwrap_or(0)
}

/// Seerr's media status (`mediaInfo.status`, and each season's).
fn status(code: i64) -> Availability {
    match code {
        2 | 3 => Availability::Requested,
        4 => Availability::Partial,
        5 => Availability::Available,
        _ => Availability::Missing,
    }
}

fn downloading(info: &Value) -> bool {
    ["downloadStatus", "downloadStatus4k"]
        .iter()
        .any(|k| info.get(*k).and_then(Value::as_array).is_some_and(|a| !a.is_empty()))
}

fn availability(info: &Value) -> Availability {
    let now = status(number(info, "status"));
    if now != Availability::Available && downloading(info) {
        Availability::Downloading
    } else {
        now
    }
}

/// One result as a title; `None` for a person, or anything without an id and a name. A list of one
/// kind may leave `mediaType` out, so the name field decides.
fn title(v: &Value) -> Option<Title> {
    let show = match text(v, "mediaType") {
        "movie" => false,
        "tv" => true,
        "" => v.get("name").is_some(),
        _ => return None,
    };
    let (name, date) = if show { ("name", "firstAirDate") } else { ("title", "releaseDate") };
    let poster = text(v, "posterPath");
    let out = Title {
        tmdb: number(v, "id"),
        show,
        name: text(v, name).to_owned(),
        year: text(v, date).chars().take(4).collect(),
        overview: text(v, "overview").to_owned(),
        // TMDB's paths are `/name.jpg`; anything else is not one.
        poster: if poster.starts_with('/') && !poster.contains("..") {
            format!("{POSTER_PREFIX}w342{poster}")
        } else {
            String::new()
        },
        availability: v.get("mediaInfo").map(availability).unwrap_or_default(),
    };
    (out.tmdb > 0 && !out.name.is_empty()).then_some(out)
}

/// A shelf or a result list, each title once.
fn titles(body: &[u8]) -> Option<Vec<Title>> {
    let page: Page = serde_json::from_slice(body).ok()?;
    let mut out: Vec<Title> = Vec::new();
    for t in page.results.iter().filter_map(title) {
        if !out.iter().any(|o| o.tmdb == t.tmdb && o.show == t.show) {
            out.push(t);
        }
    }
    Some(out)
}

/// A show's seasons, specials left out, each with how far along it is.
fn seasons(body: &[u8]) -> Option<Vec<Season>> {
    let show: Value = serde_json::from_slice(body).ok()?;
    let info = show.get("mediaInfo").cloned().unwrap_or(Value::Null);
    let list = |v: &Value, key: &str| v.get(key).and_then(Value::as_array).cloned().unwrap_or_default();
    let known = list(&info, "seasons");
    // A request not yet in the season list: pending (1) or approved (2), never declined.
    let asked: Vec<i64> = list(&info, "requests")
        .iter()
        .filter(|r| matches!(number(r, "status"), 1 | 2))
        .flat_map(|r| list(r, "seasons"))
        .map(|s| number(&s, "seasonNumber"))
        .collect();
    let busy = downloading(&info);
    Some(
        list(&show, "seasons")
            .iter()
            .filter(|s| number(s, "seasonNumber") > 0)
            .map(|s| {
                let n = number(s, "seasonNumber");
                let mut now = known
                    .iter()
                    .find(|k| number(k, "seasonNumber") == n)
                    .map_or(Availability::Missing, |k| status(number(k, "status")));
                if now == Availability::Missing && asked.contains(&n) {
                    now = Availability::Requested;
                }
                if now == Availability::Requested && busy {
                    now = Availability::Downloading;
                }
                Season { number: n, episodes: number(s, "episodeCount"), availability: now }
            })
            .collect(),
    )
}

fn get(session: &SignedIn, path: &str) -> Option<Vec<u8>> {
    session.send(Method::Get, &format!("{BASE}/{path}"), None).ok()
}

/// Whether this user can ask for anything, by the plugin's own answer.
fn usable(session: &SignedIn) -> Result<(), Unusable> {
    let Some(v) = get(session, "user-status").and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else {
        return Err(Unusable::NotSetUp);
    };
    let is = |k| v.get(k).and_then(Value::as_bool).unwrap_or(false);
    match (is("active"), is("userFound")) {
        (false, _) => Err(Unusable::NotSetUp),
        (true, false) => Err(Unusable::NoAccount),
        (true, true) => Ok(()),
    }
}

fn request(session: &SignedIn, body: Value) -> Outcome {
    let Ok(bytes) = serde_json::to_vec(&body) else { return Outcome::Failed };
    match session.send(Method::Post, &format!("{BASE}/request"), Some(&bytes)) {
        // Seerr answers 202 with a message when there is nothing left to request; a made request
        // comes back with its id.
        Ok(reply) => match serde_json::from_slice::<Value>(&reply) {
            Ok(v) if v.get("id").is_none() && v.get("message").is_some() => Outcome::Already,
            _ => Outcome::Sent,
        },
        Err(RequestError::Refused) => Outcome::Refused,
        Err(_) => Outcome::Failed,
    }
}

fn browse(session: &SignedIn) -> Shelves {
    let paths = [
        "discover/trending",
        "discover/movies",
        "discover/tv",
        "discover/movies/upcoming",
        "discover/tv/upcoming",
    ];
    let read = |path: &str| get(session, path).and_then(|b| titles(&b));
    let read = &read;
    let [trending, movies, shows, upcoming_movies, upcoming_shows] = std::thread::scope(|s| {
        let asks = paths.map(|path| nj_base::task::beside(s, "discover", move || read(path)));
        asks.map(nj_base::task::Beside::finish)
    });
    Shelves { trending, movies, shows, upcoming_movies, upcoming_shows }
}

/// A search term as a query value.
fn encoded(term: &str) -> String {
    term.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Answer `ask` for `sid`'s signed-in user. `None` when the sign-in changed meanwhile.
pub(crate) fn run(sid: ServerId, ask: Ask) -> Option<Answer> {
    let session = SignedIn::capture(sid).ok()?;
    let answer = match ask {
        Ask::Browse => match usable(&session) {
            Err(why) => Answer::Unusable(why),
            Ok(()) => Answer::Shelves(browse(&session)),
        },
        Ask::Search(query) => {
            let titles = get(&session, &format!("search?query={}&page=1", encoded(&query))).and_then(|b| titles(&b));
            Answer::Found { query, titles }
        }
        Ask::Seasons(tmdb) => Answer::Seasons {
            tmdb,
            seasons: get(&session, &format!("tv/{tmdb}")).and_then(|b| seasons(&b)),
        },
        Ask::Movie(tmdb) => Answer::Requested {
            tmdb,
            outcome: request(&session, json!({ "mediaType": "movie", "mediaId": tmdb })),
        },
        Ask::Show { tmdb, seasons } => Answer::Requested {
            tmdb,
            outcome: request(&session, json!({ "mediaType": "tv", "mediaId": tmdb, "seasons": seasons })),
        },
    };
    session.is_current().then_some(answer)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_result_page_keeps_movies_and_shows_and_reads_their_status() {
        let body = br#"{"page":1,"results":[
            {"id":1,"mediaType":"movie","title":"Heat","releaseDate":"1995-12-15","posterPath":"/a.jpg"},
            {"id":2,"mediaType":"tv","name":"Dark","firstAirDate":"2017-12-01",
             "mediaInfo":{"status":3,"downloadStatus":[{"size":1}]}},
            {"id":3,"mediaType":"person","name":"Somebody"},
            {"id":1,"mediaType":"movie","title":"Heat"},
            {"id":4,"title":"Five","mediaInfo":{"status":5}}]}"#;
        let got = titles(body).unwrap();
        assert_eq!(got.iter().map(|t| t.tmdb).collect::<Vec<_>>(), [1, 2, 4]);
        assert_eq!((got[0].year.as_str(), got[0].poster.as_str()), ("1995", "/tmdb-image/w342/a.jpg"));
        assert_eq!(got[0].availability, Availability::Missing);
        assert!(got[1].show && got[1].availability == Availability::Downloading);
        assert_eq!(got[2].availability, Availability::Available);
    }

    #[test]
    fn seasons_leave_out_specials_and_count_an_open_request() {
        let body = br#"{"seasons":[{"seasonNumber":0},{"seasonNumber":1,"episodeCount":10},
            {"seasonNumber":2,"episodeCount":8},{"seasonNumber":3}],
            "mediaInfo":{"seasons":[{"seasonNumber":1,"status":5}],
            "requests":[{"status":2,"seasons":[{"seasonNumber":2}]},{"status":3,"seasons":[{"seasonNumber":3}]}]}}"#;
        let got = seasons(body).unwrap();
        assert_eq!(got.iter().map(|s| (s.number, s.availability)).collect::<Vec<_>>(),
            [(1, Availability::Available), (2, Availability::Requested), (3, Availability::Missing)]);
    }

    #[test]
    fn a_search_term_is_encoded() {
        assert_eq!(encoded("the & one"), "the%20%26%20one");
    }
}

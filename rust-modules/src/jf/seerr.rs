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
    /// The server's own item for it, as a row key; empty when Seerr does not name one.
    pub rk: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Season {
    pub number: i64,
    pub episodes: i64,
    pub availability: Availability,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Episode {
    pub number: i64,
    pub name: String,
    /// `YYYY-MM-DD`, empty when not announced.
    pub aired: String,
}

/// What a show has aired that the server does not have.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct News {
    pub tmdb: i64,
    /// Seasons newer than any on the server, not yet asked for.
    pub new_seasons: Vec<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Filled {
    Requested,
    Failed,
}

/// What a browse page is narrowed to. Each pick is (value sent, name shown).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct Filters {
    pub sort: Option<(String, String)>,
    pub genre: Option<(String, String)>,
    pub provider: Option<(String, String)>,
    /// The country the provider list is read for; `None` until it is known.
    pub region: Option<(String, String)>,
    pub language: Option<(String, String)>,
}

/// A list a filter is picked from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Choices {
    Genres { show: bool },
    Providers { show: bool, region: String },
    Languages,
    /// The server's own streaming country.
    Region,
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
    /// One page of every movie, or every show: filtered, or searched when `query` is not empty.
    Page { show: bool, page: u32, query: String, filters: Filters },
    Choices(Choices),
    Search(String),
    /// A show's seasons.
    Seasons(i64),
    Episodes { tmdb: i64, season: i64 },
    Movie(i64),
    /// What the server's show (a row key or item id) is missing.
    News(String),
    Fill(News),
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
    /// The titles (`None`: the read failed) and whether more pages follow.
    Found { query: String, titles: Option<Vec<Title>> },
    Page { page: u32, titles: Option<Vec<Title>>, more: bool },
    Choices(Choices, Vec<(String, String)>),
    Seasons { tmdb: i64, seasons: Option<Vec<Season>> },
    Episodes { tmdb: i64, season: i64, episodes: Option<Vec<Episode>> },
    Requested { tmdb: i64, outcome: Outcome },
    News(Option<News>),
    Filled(Filled),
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
/// The row key of the server item Seerr's `mediaInfo` names, or empty.
fn library_key(info: &Value) -> String {
    let id = super::ids::normalize(text(info, "jellyfinMediaId"));
    if id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()) {
        super::ids::rating_key(&id)
    } else {
        String::new()
    }
}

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
        rk: v.get("mediaInfo").map(library_key).unwrap_or_default(),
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

/// One season's episodes.
fn episodes(body: &[u8]) -> Option<Vec<Episode>> {
    let season: Value = serde_json::from_slice(body).ok()?;
    let list = season.get("episodes")?.as_array()?;
    Some(list.iter()
        .map(|e| Episode { number: number(e, "episodeNumber"), name: text(e, "name").to_owned(),
            aired: text(e, "airDate").to_owned() })
        .filter(|e| e.number > 0)
        .collect())
}

/// The calendar date `days` after 1970-01-01, as `YYYY-MM-DD`.
fn date(days: i64) -> String {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

fn server_json(session: &SignedIn, path: String) -> Option<Value> {
    serde_json::from_slice(&session.send(Method::Get, &path, None).ok()?).ok()
}

fn news(session: &SignedIn, key: &str) -> Option<News> {
    let guid = super::favourites::item_guid(key)?;
    let item = server_json(session, format!("/Items/{guid}?userId={}", session.user))?;
    let tmdb: i64 = text(item.get("ProviderIds")?, "Tmdb").parse().ok()?;
    let held = server_json(session, format!("/Shows/{guid}/Episodes?userId={}", session.user))?;
    // Season number to the server's season id and the episode numbers it has.
    // The season numbers the server has anything of.
    let owned: std::collections::BTreeSet<i64> = held.get("Items")?.as_array()?.iter()
        .filter(|e| number(e, "IndexNumber") > 0 && text(e, "LocationType") != "Virtual")
        .map(|e| number(e, "ParentIndexNumber"))
        .filter(|season| *season > 0)
        .collect();
    let newest = *owned.iter().next_back()?;
    let listed = get(session, &format!("tv/{tmdb}")).and_then(|b| seasons(&b))?;
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok()?.as_secs();
    // Strictly before today, so no time zone makes an unaired episode count.
    let today = date((secs / 86_400) as i64);
    let aired = |e: &Episode| !e.aired.is_empty() && e.aired.as_str() < today.as_str();
    let read = |n: i64| get(session, &format!("tv/{tmdb}/season/{n}")).and_then(|b| episodes(&b));
    let new_seasons: Vec<i64> = listed.into_iter()
        .filter(|s| s.number > newest && !s.availability.settled())
        .filter(|s| read(s.number).is_some_and(|l| l.iter().any(aired)))
        .map(|s| s.number)
        .collect();
    (!new_seasons.is_empty()).then_some(News { tmdb, new_seasons })
}

/// Ask Seerr for the new seasons.
fn fill(session: &SignedIn, news: News) -> Filled {
    let body = json!({ "mediaType": "tv", "mediaId": news.tmdb, "seasons": news.new_seasons });
    match request(session, body) {
        Outcome::Sent | Outcome::Already => Filled::Requested,
        _ => Filled::Failed,
    }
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

/// The route and query of one browse page.
fn page_path(show: bool, page: u32, query: &str, f: &Filters, today: &str) -> String {
    if !query.is_empty() {
        return format!("search?query={}&page={page}", encoded(query));
    }
    let mut out = format!("discover/{}?page={page}", if show { "tv" } else { "movies" });
    let mut add = |key: &str, value: &str| out.push_str(&format!("&{key}={}", encoded(value)));
    if let Some((sort, _)) = &f.sort {
        add("sortBy", sort);
        // Newest first would otherwise open on what is years from release, and best rated on
        // what three people have voted for.
        if sort.starts_with("primary_release_date") { add("primaryReleaseDateLte", today); }
        if sort.starts_with("first_air_date") { add("firstAirDateLte", today); }
        if sort.starts_with("vote_average") { add("voteCountGte", "200"); }
    }
    if let Some((id, _)) = &f.genre { add("genre", id); }
    if let Some((code, _)) = &f.language { add("language", code); }
    if let (Some((id, _)), Some((region, _))) = (&f.provider, &f.region) {
        add("watchProviders", id);
        add("watchRegion", region);
    }
    out
}

fn browse_page(session: &SignedIn, show: bool, page: u32, query: &str, filters: &Filters) -> Answer {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let body = get(session, &page_path(show, page, query, filters, &date((secs / 86_400) as i64)));
    let more = body.as_deref()
        .and_then(|b| serde_json::from_slice::<Value>(b).ok())
        .is_some_and(|v| number(&v, "totalPages") > i64::from(page));
    let titles = body.and_then(|b| titles(&b)).map(|all| all.into_iter().filter(|t| t.show == show).collect());
    Answer::Page { page, titles, more }
}

fn choices(session: &SignedIn, what: &Choices) -> Vec<(String, String)> {
    let media = |show: &bool| if *show { "tv" } else { "movie" };
    let path = match what {
        Choices::Genres { show } => format!("discover/genreslider/{}", media(show)),
        Choices::Providers { show, region } => format!("filters/watchproviders/{}?watchRegion={region}", media(show)),
        Choices::Languages => "filters/languages".into(),
        Choices::Region => "streaming-region".into(),
    };
    let Some(v) = get(session, &path).and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { return Vec::new() };
    if *what == Choices::Region {
        let code = text(&v, "region");
        return (code.len() == 2).then(|| (code.to_owned(), code.to_owned())).into_iter().collect();
    }
    let mut list: Vec<&Value> = v.as_array().map(|a| a.iter().collect()).unwrap_or_default();
    if matches!(what, Choices::Providers { .. }) {
        list.sort_by_key(|p| p.get("displayPriority").and_then(Value::as_i64).unwrap_or(i64::MAX));
    }
    let mut out: Vec<(String, String)> = list.into_iter().filter_map(|item| {
        let (value, name) = if *what == Choices::Languages {
            (text(item, "iso_639_1").to_owned(), text(item, "english_name").to_owned())
        } else {
            (number(item, "id").to_string(), text(item, "name").to_owned())
        };
        (!name.is_empty() && !value.is_empty() && value != "0" && value != "xx").then_some((value, name))
    }).collect();
    if *what == Choices::Languages {
        // The likely picks first, the other hundred and eighty by name.
        const FIRST: [&str; 12] = ["en", "de", "fr", "es", "it", "tr", "sq", "ar", "ja", "ko", "zh", "hi"];
        out.sort_by_key(|(code, name)| (FIRST.iter().position(|f| f == code).unwrap_or(FIRST.len()), name.clone()));
    }
    out.truncate(200);
    out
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
        Ask::Page { show, page, query, filters } => browse_page(&session, show, page, &query, &filters),
        Ask::Choices(what) => {
            let list = choices(&session, &what);
            Answer::Choices(what, list)
        }
        Ask::Search(query) => {
            let titles = get(&session, &format!("search?query={}&page=1", encoded(&query))).and_then(|b| titles(&b));
            Answer::Found { query, titles }
        }
        Ask::Seasons(tmdb) => Answer::Seasons {
            tmdb,
            seasons: get(&session, &format!("tv/{tmdb}")).and_then(|b| seasons(&b)),
        },
        Ask::Episodes { tmdb, season } => Answer::Episodes {
            tmdb,
            season,
            episodes: get(&session, &format!("tv/{tmdb}/season/{season}")).and_then(|b| episodes(&b)),
        },
        Ask::News(key) => Answer::News(news(&session, &key)),
        Ask::Fill(found) => Answer::Filled(fill(&session, found)),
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

    #[test]
    fn a_browse_page_asks_for_what_was_picked() {
        let pick = |v: &str| Some((v.to_owned(), String::new()));
        assert_eq!(page_path(false, 2, "", &Filters::default(), "2026-12-26"), "discover/movies?page=2");
        let f = Filters { sort: pick("first_air_date.desc"), genre: pick("18"), provider: pick("8"),
            region: pick("DE"), language: pick("ja") };
        assert_eq!(page_path(true, 1, "", &f, "2026-12-26"),
            "discover/tv?page=1&sortBy=first_air_date.desc&firstAirDateLte=2026-12-26&genre=18&language=ja&watchProviders=8&watchRegion=DE");
        assert_eq!(page_path(true, 1, "a b", &f, "2026-12-26"), "search?query=a%20b&page=1");
    }
}

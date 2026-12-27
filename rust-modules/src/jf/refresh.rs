//! *Refresh library* in the profile menu: have the server scan, wait for it, and say whether
//! anything new turned up. Also holds the short notice the loop draws top right.
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use super::signed_in::SignedIn;
use crate::catalog::ServerId;
use crate::http::Method;

/// The words, and when they go; `None` stays until something else is posted.
static NOTICE: Mutex<Option<(String, Option<Instant>)>> = Mutex::new(None);
static BUSY: AtomicBool = AtomicBool::new(false);
static RELOAD: AtomicBool = AtomicBool::new(false);
/// What the library held after the last refresh: how many titles, and the newest.
static SEEN: Mutex<Option<(i64, String)>> = Mutex::new(None);

const SHOWN: Duration = Duration::from_secs(6);

fn show(text: &str, until: Option<Instant>) {
    *NOTICE.lock().unwrap_or_else(|e| e.into_inner()) = Some((text.to_owned(), until));
    nj_machine::idle::invalidate();
}

pub(crate) fn post(text: &str) {
    show(text, Some(Instant::now() + SHOWN));
}

/// The notice to draw, if one is up, and whether the work it speaks of is still going.
pub(crate) fn notice() -> Option<(String, bool)> {
    NOTICE.lock().unwrap_or_else(|e| e.into_inner()).as_ref().map(|n| (n.0.clone(), n.1.is_none()))
}

/// One call per frame: retire an expired notice, and say whether the pages should be read again.
pub(crate) fn tick() -> bool {
    let mut notice = NOTICE.lock().unwrap_or_else(|e| e.into_inner());
    if notice.as_ref().is_some_and(|n| n.1.is_some_and(|until| Instant::now() >= until)) {
        *notice = None;
        nj_machine::idle::invalidate();
    }
    RELOAD.swap(false, Ordering::SeqCst)
}

fn holds(session: &SignedIn) -> Option<(i64, String)> {
    let path = format!(
        "/Items?userId={}&Recursive=true&IncludeItemTypes=Movie,Series,Episode&IsMissing=false&SortBy=DateCreated&SortOrder=Descending&Limit=1",
        session.user
    );
    let v: serde_json::Value = serde_json::from_slice(&session.send(Method::Get, &path, None).ok()?).ok()?;
    let newest = v.get("Items")?.as_array()?.first().and_then(|i| i.get("Id")?.as_str()).unwrap_or("");
    Some((v.get("TotalRecordCount")?.as_i64()?, newest.to_owned()))
}

/// Whether the library scan is running; `None` when the server did not say.
fn scanning(session: &SignedIn) -> Option<bool> {
    let body = session.send(Method::Get, "/ScheduledTasks", None).ok()?;
    let tasks = serde_json::from_slice::<serde_json::Value>(&body).ok()?;
    let field = |t: &serde_json::Value, k: &str| t.get(k).and_then(|v| v.as_str()).unwrap_or("").to_owned();
    Some(tasks.as_array()?.iter().any(|t| field(t, "Key") == "RefreshLibrary" && field(t, "State") != "Idle"))
}

fn run(sid: ServerId) {
    let Ok(session) = SignedIn::capture(sid) else { return post("Could not refresh the library") };
    show("Refreshing\u{2026}", None);
    let before = SEEN.lock().unwrap_or_else(|e| e.into_inner()).clone().or_else(|| holds(&session));
    let scan = session.send(Method::Post, "/Library/Refresh", None);
    if scan.is_ok() {
        // Until the scan is over, or the server stops answering; the first wait lets it start.
        let mut unanswered = 0;
        while unanswered < 20 {
            std::thread::sleep(Duration::from_secs(3));
            match scanning(&session) {
                Some(true) => unanswered = 0,
                Some(false) => break,
                None => unanswered += 1,
            }
        }
    }
    let after = holds(&session);
    RELOAD.store(true, Ordering::SeqCst);
    let new = matches!((&before, &after), (Some(b), Some(a)) if a.0 > b.0 || (a.0 == b.0 && a.1 != b.1));
    post(match (&after, new, scan.is_ok()) {
        (None, ..) => "Could not refresh the library",
        (_, true, _) => "New content has been added",
        (_, false, true) => "Library refreshed, nothing new",
        (_, false, false) => "Reloaded. Only an admin can start a scan",
    });
    if after.is_some() {
        *SEEN.lock().unwrap_or_else(|e| e.into_inner()) = after;
    }
}

pub(crate) fn start(sid: ServerId) {
    if BUSY.swap(true, Ordering::SeqCst) {
        // Its spinner is already up.
        return;
    }
    let spawned = nj_base::task::spawn_small("library-refresh", move || {
        run(sid);
        BUSY.store(false, Ordering::SeqCst);
    });
    if !spawned {
        BUSY.store(false, Ordering::SeqCst);
    }
}

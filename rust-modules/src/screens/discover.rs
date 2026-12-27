//! The Discover tab: movies and shows from Seerr, most of them not in the library yet, and a button
//! that asks for one.
//!
//! A search field sits over five shelves (trending, popular and upcoming); a submitted search
//! replaces them with what it found, and Back returns to them. Selecting a card opens a panel over
//! the page: a movie has one *Request*, a show one button a season and one for every missing
//! season. The page owns its data, read off the loop through [`AppFx::Discover`] from
//! [`crate::jf::seerr`], which holds every call to the server.
use std::borrow::Cow;
use std::ffi::CString;
use std::sync::mpsc::{self, Receiver, TryRecvError};

use crate::catalog::ServerId;
use crate::jf::seerr::{Answer, Ask, Availability, Choices, Episode, Filters, Outcome, Season, Shelves, Title, Unusable};
use crate::screens::registry::{AppFx, AppLike, ContentArg, ContentReq, HomeTab};
use crate::ui::card_row::{self, CardRow, RowStyle, TileLabel};
use crate::ui::consts::{CARD_H, CARD_W, MARGIN_X, MARGIN_Y, SCR_H, SCR_W};
use crate::ui::frame::Budget;
use crate::ui::label::{HAlign, Label};
use crate::ui::screen::{Activate, At, AxisMask, Dir, DrawFrame, EdgeRule, ElemKind, Focusable, GroupKind,
    GroupSpec, Hover, Link, Placed, RenderStrategy, Screen, ScreenEvent, Seat, Step, Stop};
use crate::ui::text_buffer::TextBuffer;
use crate::ui::text_view::TextView;
use crate::ui::theme::{self, space};
use crate::ui::widgets::{self, Art, Button, PageGround, StatusKind, StatusOverlay};
use crate::ui::{Env, Painter, Rect, Spring, View};
use nj_machine::machine::{Canon, Cx, Delivery, Edge, Effects, EntryId, FocusKey, Fx, GroupId, Handled,
    InputKind, InstanceId, Key, LogicalState, Machine, MachineId, TextEdit};
use nj_machine::present::Provenance;
use nj_platform::i18n::msg;

pub(crate) const NAME: &str = "discover";
pub(crate) const SHAPE: &str = "Discover{sid:u32,query:str,found:str,browse:u32,filters:str,editing:bool,busy:bool,asking:bool,unusable:u32,next_elem:u32,rows:[{kind:u32,elems:[u32],titles:[{tmdb:u64,availability:u32}],motion:CardRow}],sheet:{tmdb:u64,show:bool,seasons:[{number:u64,availability:u32}],note:u32},scroll:f32,velocity:f32,scroll_target:f32,ground:PageGround}";

const FIELD: u32 = 1;
const RETRY: u32 = 2;
const ALL_MOVIES: u32 = 3;
const ALL_SHOWS: u32 = 4;
const FILTERS: u32 = 5;
/// Titles in a row of a browse page.
const COLUMNS: usize = 6;
/// The panel's buttons, from the top.
const SHEET_FIRST: u32 = 0x10;
/// The first card's element, far above any panel button and far below the tab strip.
const FIRST_ELEM: u32 = 0x0100_0000;
const FIELD_GROUP: GroupId = GroupId(0x4453_0010);
const STATUS_GROUP: GroupId = GroupId(0x4453_0011);
const SHEET_GROUP: GroupId = GroupId(0x4453_0012);

const FIELD_TOP: f32 = widgets::TOP_BAR_BOTTOM + space::MD;
const FIELD_W: f32 = 760.0;
const PILL_W: f32 = 340.0;
const FIELD_H: f32 = 72.0;
const CONTENT_TOP: f32 = FIELD_TOP + FIELD_H + space::LG;
const HEAD_TO_ROW: f32 = 60.0;

const PANEL: Rect = Rect { x: 260.0, y: 156.0, w: 1400.0, h: 820.0 };
const PAD: f32 = 56.0;
const POSTER_W: f32 = 380.0;
const BUTTON_W: f32 = 660.0;
const BUTTON_H: f32 = 68.0;
const BUTTON_GAP: f32 = 14.0;
/// Buttons on screen at once; a long season list scrolls.
const BUTTONS_SHOWN: usize = 4;
/// The same for the filter panel, which has no poster or text to make room for.
const FILTERS_SHOWN: usize = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Kind { Trending, Movies, Shows, UpcomingMovies, UpcomingShows, Grid(u16) }

impl Kind {
    fn ordinal(self) -> u32 {
        match self {
            Kind::Trending => 0, Kind::Movies => 1, Kind::Shows => 2,
            Kind::UpcomingMovies => 3, Kind::UpcomingShows => 4,
            Kind::Grid(n) => 0x100 + u32::from(n),
        }
    }
    fn group(self) -> GroupId { GroupId(0x4453_0000 + self.ordinal()) }
    fn title(self) -> &'static str {
        match self {
            Kind::Trending => msg::jellyfin_discover_trending(),
            Kind::Movies => msg::jellyfin_discover_movies(),
            Kind::Shows => msg::jellyfin_discover_shows(),
            Kind::UpcomingMovies => msg::jellyfin_discover_upcoming_movies(),
            Kind::UpcomingShows => msg::jellyfin_discover_upcoming_shows(),
            // The page names its grid itself.
            Kind::Grid(_) => "",
        }
    }
}

fn style() -> RowStyle { RowStyle { w: CARD_W, h: CARD_H, ..RowStyle::HOME } }

fn status_word(a: Availability) -> Option<&'static str> {
    Some(match a {
        Availability::Missing => return None,
        Availability::Requested => msg::jellyfin_discover_requested(),
        Availability::Downloading => msg::jellyfin_discover_downloading(),
        Availability::Partial => msg::jellyfin_discover_partial(),
        Availability::Available => msg::jellyfin_discover_available(),
    })
}

fn c(s: &str) -> CString { CString::new(s.replace('\0', "")).unwrap_or_default() }

struct Row {
    kind: Kind,
    titles: Vec<Title>,
    elems: Vec<u32>,
    motion: CardRow,
}

/// What a panel button does.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Act { Movie, AllSeasons, Season(i64), Open(i64), Back, Close, Nothing,
    /// The filter panel: open one filter's list, pick from it, or clear them all.
    Choose(Cat), Pick(usize), Clear }

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cat { Sort, Genre, Provider, Region, Language }

/// The filter panel's state.
struct FilterView {
    show: bool,
    picks: Filters,
    /// The list open for picking; none on the panel's front.
    open: Option<Cat>,
    /// That list, `None` while it is on its way.
    options: Option<Vec<(String, String)>>,
}

const COUNTRIES: [(&str, &str); 30] = [("US", "United States"), ("GB", "United Kingdom"), ("DE", "Germany"),
    ("AT", "Austria"), ("CH", "Switzerland"), ("FR", "France"), ("IT", "Italy"), ("ES", "Spain"), ("PT", "Portugal"),
    ("NL", "Netherlands"), ("BE", "Belgium"), ("LU", "Luxembourg"), ("DK", "Denmark"), ("SE", "Sweden"),
    ("NO", "Norway"), ("FI", "Finland"), ("PL", "Poland"), ("GR", "Greece"), ("TR", "Turkey"), ("AL", "Albania"),
    ("IE", "Ireland"), ("CA", "Canada"), ("AU", "Australia"), ("NZ", "New Zealand"), ("JP", "Japan"),
    ("KR", "South Korea"), ("IN", "India"), ("BR", "Brazil"), ("MX", "Mexico"), ("AE", "United Arab Emirates")];

fn country(code: &str) -> (String, String) {
    let name = COUNTRIES.iter().find(|(c, _)| *c == code).map_or(code, |(_, n)| n);
    (code.to_owned(), name.to_owned())
}

fn sorts(show: bool) -> Vec<(String, String)> {
    let newest = if show { "first_air_date.desc" } else { "primary_release_date.desc" };
    [("popularity.desc", "Most popular"), ("vote_average.desc", "Best rated"), (newest, "Newest")]
        .iter().map(|(v, n)| ((*v).to_owned(), (*n).to_owned())).collect()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Note { None, Loading, SeasonsFailed, EpisodesFailed, Sending, Sent, Already, Refused, Failed }

struct Sheet {
    title: Title,
    /// The card it was opened from, for focus to return to.
    from: u32,
    seasons: Vec<Season>,
    /// The season whose episodes are showing; none while the seasons are.
    open: Option<i64>,
    episodes: Vec<Episode>,
    note: Note,
    buttons: Vec<(CString, Act)>,
    /// The first button on screen.
    first: usize,
    /// Set when the panel is the filters rather than a title.
    filters: Option<FilterView>,
}

impl Sheet {
    fn new(title: Title, from: u32) -> Self {
        let note = if title.show { Note::Loading } else { Note::None };
        let mut sheet = Self { title, from, seasons: Vec::new(), open: None, episodes: Vec::new(), note, buttons: Vec::new(), first: 0, filters: None };
        sheet.build();
        sheet
    }

    fn filtering(show: bool, picks: Filters) -> Self {
        let mut sheet = Self::new(Title::default(), 0);
        sheet.filters = Some(FilterView { show, picks, open: None, options: None });
        sheet.note = Note::None;
        sheet.build();
        sheet
    }

    fn build_filters(&mut self) {
        let Some(view) = &self.filters else { return };
        let picks = &view.picks;
        let mut buttons = Vec::new();
        if view.open.is_none() {
            let name = |pick: &Option<(String, String)>, or: &str| pick.as_ref().map_or_else(|| or.to_owned(), |p| p.1.clone());
            for (cat, label) in [
                (Cat::Sort, format!("Sort  ·  {}", name(&picks.sort, "Most popular"))),
                (Cat::Genre, format!("Genre  ·  {}", name(&picks.genre, "Any"))),
                (Cat::Provider, format!("Provider  ·  {}", name(&picks.provider, "Any"))),
                (Cat::Region, format!("Provider country  ·  {}", name(&picks.region, "..."))),
                (Cat::Language, format!("Language  ·  {}", name(&picks.language, "Any"))),
            ] {
                buttons.push((c(&label), Act::Choose(cat)));
            }
            buttons.push((c("Clear filters"), Act::Clear));
            buttons.push((c("Show results"), Act::Close));
        } else {
            buttons.push((c(msg::settings_back()), Act::Back));
            match &view.options {
                None => buttons.push((c(msg::jellyfin_discover_loading()), Act::Nothing)),
                Some(list) => {
                    if !matches!(view.open, Some(Cat::Sort | Cat::Region)) {
                        buttons.push((c("Any"), Act::Pick(usize::MAX)));
                    }
                    for (i, (_, name)) in list.iter().enumerate() {
                        let name: String = name.chars().take(40).collect();
                        buttons.push((c(&name), Act::Pick(i)));
                    }
                }
            }
        }
        self.buttons = buttons;
        self.first = self.first.min(self.buttons.len().saturating_sub(self.shown()));
    }

    fn shown(&self) -> usize { if self.filters.is_some() { FILTERS_SHOWN } else { BUTTONS_SHOWN } }

    /// The buttons the title's state calls for. Close is always last.
    fn build(&mut self) {
        if self.filters.is_some() { return self.build_filters(); }
        let mut buttons = Vec::new();
        if !self.title.show {
            if !self.title.availability.settled() {
                buttons.push((c(msg::jellyfin_discover_request()), Act::Movie));
            }
        } else if let Some(n) = self.open {
            if self.seasons.iter().any(|s| s.number == n && !s.availability.settled()) {
                let label = format!("{}  ·  {}", msg::jellyfin_discover_request(), msg::jellyfin_discover_season(n));
                buttons.push((c(&label), Act::Season(n)));
            }
            buttons.push((c(msg::settings_back()), Act::Back));
            for e in &self.episodes {
                let name: String = e.name.chars().take(38).collect();
                buttons.push((c(&format!("{}. {name}", e.number)), Act::Nothing));
            }
        } else {
            if self.seasons.iter().any(|s| !s.availability.settled()) {
                buttons.push((c(msg::jellyfin_discover_all_seasons()), Act::AllSeasons));
            }
            for s in &self.seasons {
                let mut label = msg::jellyfin_discover_season(s.number);
                if let Some(word) = status_word(s.availability) {
                    label = format!("{label}  ·  {word}");
                }
                buttons.push((c(&label), Act::Open(s.number)));
            }
        }
        buttons.push((c(msg::jellyfin_discover_close()), Act::Close));
        self.buttons = buttons;
        self.first = self.first.min(self.buttons.len().saturating_sub(BUTTONS_SHOWN));
    }

    /// Scroll so button `index` is on screen.
    fn reveal(&mut self, index: usize) {
        if index < self.first {
            self.first = index;
        } else if index >= self.first + self.shown() {
            self.first = index + 1 - self.shown();
        }
    }

    fn button_rect(&self, index: usize) -> Rect {
        let shown = index.saturating_sub(self.first) as f32;
        let top = PANEL.y + PANEL.h - PAD - self.shown() as f32 * (BUTTON_H + BUTTON_GAP) + BUTTON_GAP;
        let x = if self.filters.is_some() { PANEL.x + (PANEL.w - BUTTON_W) * 0.5 } else { PANEL.x + PAD * 2.0 + POSTER_W };
        Rect::new(x, top + shown * (BUTTON_H + BUTTON_GAP), BUTTON_W, BUTTON_H)
    }

    fn visible(&self) -> std::ops::Range<usize> { self.first..(self.first + self.shown()).min(self.buttons.len()) }

    fn note_text(&self) -> Option<&'static str> {
        Some(match self.note {
            Note::None => return status_word(self.title.availability),
            Note::Loading => msg::jellyfin_discover_loading(),
            Note::SeasonsFailed => msg::jellyfin_discover_seasons_failed(),
            Note::EpisodesFailed => msg::jellyfin_discover_failed(),
            Note::Sending => msg::jellyfin_discover_sending(),
            Note::Sent => msg::jellyfin_discover_sent(),
            Note::Already => msg::jellyfin_discover_already(),
            Note::Refused => msg::jellyfin_discover_refused(),
            Note::Failed => msg::jellyfin_discover_send_failed(),
        })
    }
}

/// A request on its way: the title, and the seasons asked for (none for a movie).
struct Pending {
    tmdb: i64,
    show: bool,
    seasons: Vec<i64>,
    receipt: Receiver<Option<Answer>>,
}

pub(crate) struct DiscoverScreen {
    entry: EntryId,
    instance: InstanceId,
    sid: ServerId,
    /// The field's text.
    query: TextBuffer,
    editing: bool,
    /// The browse page that is up: every show (`true`) or every movie; none on the shelves.
    browse: Option<bool>,
    filters: Filters,
    /// The browse page's submitted search.
    found_for: String,
    /// The last browse page that landed, and whether more follow.
    page: u32,
    more: bool,
    page_receipt: Option<Receiver<Option<Answer>>>,
    choices_receipt: Option<Receiver<Option<Answer>>>,
    /// The shelves or a search.
    receipt: Option<Receiver<Option<Answer>>>,
    seasons_receipt: Option<Receiver<Option<Answer>>>,
    episodes_receipt: Option<Receiver<Option<Answer>>>,
    pending: Option<Pending>,
    shelves: Vec<Row>,
    found: Vec<Row>,
    /// The last read of what is showing failed outright.
    failed: bool,
    unusable: Option<Unusable>,
    sheet: Option<Sheet>,
    wait: widgets::PageWait,
    next_elem: u32,
    scroll: Spring,
    scroll_target: f32,
    ground: PageGround,
}

/// A title the Search page found in Seerr, waiting for this page to open its panel.
static FROM_SEARCH: std::sync::Mutex<Option<Title>> = std::sync::Mutex::new(None);

pub(crate) fn open_from_search(title: Title) {
    *FROM_SEARCH.lock().unwrap_or_else(|e| e.into_inner()) = Some(title);
}

/// A sheet opened from Search has no card here; closing it goes back.
const FROM_SEARCH_ELEM: u32 = 0;

fn block_h(expansion: f32) -> f32 {
    HEAD_TO_ROW + CARD_H + crate::ui::consts::UNDER_LABEL_AIR + card_row::under_band(expansion)
}

impl DiscoverScreen {
    pub(crate) fn new(entry: EntryId, instance: InstanceId, sid: ServerId) -> Self {
        Self { entry, instance, sid, query: TextBuffer::new(String::new(), 0), editing: false,
            browse: None, filters: Filters::default(), page: 0, more: false, page_receipt: None, choices_receipt: None, found_for: String::new(), receipt: None, seasons_receipt: None, episodes_receipt: None, pending: None, shelves: Vec::new(),
            found: Vec::new(), failed: false, unusable: None, sheet: None, wait: Default::default(),
            next_elem: FIRST_ELEM, scroll: Spring::at(0.0), scroll_target: 0.0, ground: PageGround::new() }
    }

    fn key(&self, elem: u32) -> FocusKey<u32> { FocusKey { entry: self.entry, elem } }

    fn browsing(&self) -> bool { self.browse.is_some() }

    fn rows(&self) -> &[Row] { if self.browsing() { &self.found } else { &self.shelves } }

    /// The row's height; only a browse page's first row has a heading.
    fn row_h(&self, index: usize, expansion: f32) -> f32 {
        block_h(expansion) - HEAD_TO_ROW + self.head(index)
    }

    fn head(&self, index: usize) -> f32 { if self.browsing() && index > 0 { space::MD } else { HEAD_TO_ROW } }

    fn heading(&self) -> String {
        let what = if self.browse == Some(true) { "TV shows" } else { "movies" };
        if !self.found_for.is_empty() {
            format!("Results for \u{201c}{}\u{201d}", self.found_for)
        } else {
            let f = &self.filters;
            let picks: Vec<&str> = [&f.genre, &f.provider, &f.language].iter().filter_map(|p| p.as_ref().map(|p| p.1.as_str())).collect();
            if picks.is_empty() { format!("All {what}") } else { format!("All {what}  ·  {}", picks.join("  ·  ")) }
        }
    }

    fn ask<H: AppLike>(&self, ask: Ask, fx: &mut Effects<'_, H>) -> Receiver<Option<Answer>> {
        let (reply, receipt) = mpsc::channel();
        fx.push(Fx::App(AppFx::Discover { sid: self.sid, ask, reply }));
        receipt
    }

    /// Read what the page is showing, replacing any read still on its way.
    fn read<H: AppLike>(&mut self, fx: &mut Effects<'_, H>) {
        self.failed = false;
        if self.browsing() {
            self.found.clear();
            self.page = 0;
            self.more = true;
            self.next_page(fx);
        } else {
            self.receipt = Some(self.ask(Ask::Browse, fx));
        }
    }

    fn next_page<H: AppLike>(&mut self, fx: &mut Effects<'_, H>) {
        let Some(show) = self.browse else { return };
        let ask = Ask::Page { show, page: self.page + 1, query: self.found_for.clone(), filters: self.filters.clone() };
        self.page_receipt = Some(self.ask(ask, fx));
    }

    /// Lay `titles` out after what the grid has, six to a row.
    fn grow(&mut self, titles: Vec<Title>) {
        for title in titles {
            if self.found.iter().any(|r| r.titles.iter().any(|t| t.tmdb == title.tmdb)) { continue; }
            if self.found.last().map_or(true, |r| r.titles.len() >= COLUMNS) {
                let kind = Kind::Grid(self.found.len() as u16);
                self.found.push(Row { kind, titles: Vec::new(), elems: Vec::new(), motion: CardRow::new() });
            }
            self.next_elem += 1;
            if let Some(row) = self.found.last_mut() {
                row.titles.push(title);
                row.elems.push(self.next_elem);
            }
        }
    }

    fn land_page<H: AppLike>(&mut self, answer: Option<Answer>, fx: &mut Effects<'_, H>) {
        match answer {
            Some(Answer::Page { page, titles: Some(titles), more }) => {
                self.page = page;
                self.more = more;
                let had = self.found.iter().map(|r| r.titles.len()).sum::<usize>();
                self.grow(titles);
                // A page that brought nothing new (all filtered away) does not end the list.
                let now = self.found.iter().map(|r| r.titles.len()).sum::<usize>();
                if now == had && more && page < 40 { self.next_page(fx); }
            }
            _ => {
                self.more = false;
                self.failed = self.found.is_empty();
            }
        }
    }

    /// Show every movie or every show, or (with `None`) go back to the shelves.
    fn enter<H: AppLike>(&mut self, show: Option<bool>, fx: &mut Effects<'_, H>) {
        let from = if self.browse == Some(true) { ALL_SHOWS } else { ALL_MOVIES };
        self.keyboard(false, fx);
        if show != self.browse { self.filters = Filters { region: self.filters.region.take(), ..Filters::default() }; }
        self.browse = show;
        self.query.edit(&TextEdit::Clear);
        self.found_for.clear();
        self.found.clear();
        self.page_receipt = None;
        self.failed = false;
        self.scroll_target = 0.0;
        self.scroll.pos = 0.0;
        if show.is_some() {
            if self.filters.region.is_none() {
                self.choices_receipt = Some(self.ask(Ask::Choices(Choices::Region), fx));
            }
            self.read(fx);
            fx.seat(nj_machine::machine::FocusTarget::Elem(self.key(FIELD)));
        } else {
            if self.shelves.is_empty() { self.read(fx); }
            fx.seat(nj_machine::machine::FocusTarget::Elem(self.key(from)));
        }
        fx.invalidate(Provenance::Input);
    }

    fn open_filters<H: AppLike>(&mut self, fx: &mut Effects<'_, H>) {
        let Some(show) = self.browse else { return };
        self.keyboard(false, fx);
        let mut picks = self.filters.clone();
        picks.region.get_or_insert_with(|| country("US"));
        self.sheet = Some(Sheet::filtering(show, picks));
        fx.seat(nj_machine::machine::FocusTarget::Elem(self.key(SHEET_FIRST)));
        fx.invalidate(Provenance::Input);
    }

    fn land_choices(&mut self, answer: Option<Answer>) {
        let Some(Answer::Choices(what, list)) = answer else { return };
        if what == Choices::Region {
            let code = list.first().map_or("US", |p| p.0.as_str());
            self.filters.region = Some(country(code));
            return;
        }
        let Some(sheet) = &mut self.sheet else { return };
        let Some(view) = &mut sheet.filters else { return };
        view.options = Some(list);
        sheet.build();
    }

    /// One press inside the filter panel.
    fn filter_press<H: AppLike>(&mut self, act: Act, fx: &mut Effects<'_, H>) {
        let Some(sheet) = &mut self.sheet else { return };
        let Some(view) = &mut sheet.filters else { return };
        let mut ask = None;
        match act {
            Act::Choose(cat) => {
                view.open = Some(cat);
                let show = view.show;
                view.options = match cat {
                    Cat::Sort => Some(sorts(show)),
                    Cat::Region => Some(COUNTRIES.iter().map(|(code, _)| country(code)).collect()),
                    _ => None,
                };
                let region = view.picks.region.as_ref().map_or_else(|| "US".to_owned(), |r| r.0.clone());
                ask = match cat {
                    Cat::Genre => Some(Choices::Genres { show }),
                    Cat::Provider => Some(Choices::Providers { show, region }),
                    Cat::Language => Some(Choices::Languages),
                    _ => None,
                };
            }
            Act::Pick(i) => {
                let pick = view.options.as_ref().and_then(|o| o.get(i)).cloned();
                match view.open.take() {
                    Some(Cat::Sort) => view.picks.sort = pick,
                    Some(Cat::Genre) => view.picks.genre = pick,
                    Some(Cat::Provider) => view.picks.provider = pick,
                    // Providers differ from country to country.
                    Some(Cat::Region) => { view.picks.region = pick; view.picks.provider = None; }
                    Some(Cat::Language) => view.picks.language = pick,
                    None => {}
                }
            }
            Act::Back => view.open = None,
            Act::Clear => view.picks = Filters { region: view.picks.region.take(), ..Filters::default() },
            _ => return,
        }
        sheet.first = 0;
        sheet.build();
        self.choices_receipt = ask.map(|what| self.ask(Ask::Choices(what), fx));
        fx.seat(nj_machine::machine::FocusTarget::Elem(self.key(SHEET_FIRST)));
        fx.invalidate(Provenance::Input);
    }

    fn poll<H: AppLike>(&mut self, fx: &mut Effects<'_, H>) {
        fn take(receipt: &mut Option<Receiver<Option<Answer>>>) -> Option<Option<Answer>> {
            let answer = match receipt.as_ref()?.try_recv() {
                Ok(answer) => answer,
                Err(TryRecvError::Disconnected) => None,
                Err(TryRecvError::Empty) => return None,
            };
            *receipt = None;
            Some(answer)
        }
        let mut landed = false;
        if let Some(answer) = take(&mut self.page_receipt) {
            self.land_page(answer, fx);
            landed = true;
        }
        if let Some(answer) = take(&mut self.choices_receipt) {
            self.land_choices(answer);
            landed = true;
        }
        if let Some(answer) = take(&mut self.receipt) {
            self.land(answer);
            landed = true;
        }
        if let Some(answer) = take(&mut self.seasons_receipt) {
            self.land_seasons(answer);
            landed = true;
        }
        if let Some(answer) = take(&mut self.episodes_receipt) {
            self.land_episodes(answer);
            // The list grew under the focus: seat it on the first button again.
            fx.seat(nj_machine::machine::FocusTarget::Elem(self.key(SHEET_FIRST)));
            landed = true;
        }
        let answered = self.pending.as_ref().and_then(|pending| match pending.receipt.try_recv() {
            Ok(answer) => Some(answer),
            Err(TryRecvError::Disconnected) => Some(None),
            Err(TryRecvError::Empty) => None,
        });
        if let Some(answer) = answered {
            if let Some(pending) = self.pending.take() {
                self.land_request(pending, answer);
                landed = true;
            }
        }
        if landed {
            fx.invalidate(Provenance::Landing(fx.from()));
        }
    }

    fn row(&mut self, kind: Kind, titles: Vec<Title>, previous: &mut Vec<Row>) -> Option<Row> {
        let had = previous.iter().position(|row| row.kind == kind).map(|i| previous.remove(i));
        if titles.is_empty() { return None; }
        // A title that stayed on its shelf keeps its key, so focus stays on it.
        let elems = titles.iter().map(|title| {
            let kept = had.as_ref().and_then(|row| {
                row.titles.iter().position(|t| t.tmdb == title.tmdb && t.show == title.show).map(|i| row.elems[i])
            });
            kept.unwrap_or_else(|| { self.next_elem += 1; self.next_elem })
        }).collect();
        let motion = had.map_or_else(CardRow::new, |row| row.motion);
        Some(Row { kind, titles, elems, motion })
    }

    fn land(&mut self, answer: Option<Answer>) {
        match answer {
            Some(Answer::Unusable(why)) => {
                self.unusable = Some(why);
                self.shelves.clear();
            }
            Some(Answer::Shelves(shelves)) => {
                self.unusable = None;
                self.land_shelves(shelves);
            }
            _ => self.failed = self.rows().is_empty(),
        }
        self.scroll_target = self.scroll_target.min(self.max_scroll());
    }

    fn land_shelves(&mut self, shelves: Shelves) {
        let lists = [
            (Kind::Trending, shelves.trending),
            (Kind::Movies, shelves.movies),
            (Kind::Shows, shelves.shows),
            (Kind::UpcomingMovies, shelves.upcoming_movies),
            (Kind::UpcomingShows, shelves.upcoming_shows),
        ];
        let failed = lists.iter().all(|(_, list)| list.is_none());
        let mut previous = std::mem::take(&mut self.shelves);
        for (kind, titles) in lists {
            match titles {
                Some(titles) => {
                    let row = self.row(kind, titles, &mut previous);
                    self.shelves.extend(row);
                }
                // A shelf that was not read keeps what it had.
                None => {
                    if let Some(i) = previous.iter().position(|row| row.kind == kind) {
                        self.shelves.push(previous.remove(i));
                    }
                }
            }
        }
        self.failed = failed && self.shelves.is_empty();
    }

    fn land_seasons(&mut self, answer: Option<Answer>) {
        let Some(sheet) = &mut self.sheet else { return };
        match answer {
            Some(Answer::Seasons { tmdb, seasons: Some(seasons) }) if tmdb == sheet.title.tmdb => {
                sheet.seasons = seasons;
                sheet.note = Note::None;
            }
            _ => sheet.note = Note::SeasonsFailed,
        }
        sheet.build();
    }

    fn land_episodes(&mut self, answer: Option<Answer>) {
        let Some(sheet) = &mut self.sheet else { return };
        match answer {
            Some(Answer::Episodes { tmdb, season, episodes: Some(episodes) })
                if tmdb == sheet.title.tmdb && Some(season) == sheet.open =>
            {
                sheet.episodes = episodes;
                sheet.note = Note::None;
            }
            _ => sheet.note = Note::EpisodesFailed,
        }
        sheet.build();
    }

    /// Show one season's episodes, or go back to the seasons.
    fn show_season<H: AppLike>(&mut self, season: Option<i64>, fx: &mut Effects<'_, H>) {
        let Some(sheet) = &mut self.sheet else { return };
        sheet.open = season;
        sheet.episodes.clear();
        sheet.first = 0;
        sheet.note = if season.is_some() { Note::Loading } else { Note::None };
        sheet.build();
        let tmdb = sheet.title.tmdb;
        self.episodes_receipt = season.map(|season| self.ask(Ask::Episodes { tmdb, season }, fx));
        fx.seat(nj_machine::machine::FocusTarget::Elem(self.key(SHEET_FIRST)));
        fx.invalidate(Provenance::Input);
    }

    fn land_request(&mut self, pending: Pending, answer: Option<Answer>) {
        let outcome = match answer {
            Some(Answer::Requested { outcome, .. }) => outcome,
            _ => Outcome::Failed,
        };
        let accepted = matches!(outcome, Outcome::Sent | Outcome::Already);
        if accepted {
            let same = |t: &&mut Title| t.tmdb == pending.tmdb && t.show == pending.show;
            for row in self.shelves.iter_mut().chain(&mut self.found) {
                for title in row.titles.iter_mut().filter(same) {
                    if !title.availability.settled() { title.availability = Availability::Requested; }
                }
            }
        }
        let Some(sheet) = self.sheet.as_mut()
            .filter(|s| s.title.tmdb == pending.tmdb && s.title.show == pending.show) else { return };
        if accepted {
            if !sheet.title.availability.settled() { sheet.title.availability = Availability::Requested; }
            for season in sheet.seasons.iter_mut().filter(|s| pending.seasons.contains(&s.number)) {
                if !season.availability.settled() { season.availability = Availability::Requested; }
            }
        }
        sheet.note = match outcome {
            Outcome::Sent => Note::Sent,
            Outcome::Already => Note::Already,
            Outcome::Refused => Note::Refused,
            Outcome::Failed => Note::Failed,
        };
        sheet.build();
    }

    fn locate(&self, elem: u32) -> Option<(usize, usize)> {
        self.rows().iter().enumerate()
            .find_map(|(row, model)| model.elems.iter().position(|e| *e == elem).map(|col| (row, col)))
    }

    fn top(&self, index: usize) -> f32 {
        CONTENT_TOP + self.rows().iter().take(index).enumerate()
            .map(|(i, row)| self.row_h(i, row.motion.band_expand())).sum::<f32>()
    }

    fn max_scroll(&self) -> f32 { (self.top(self.rows().len()) + MARGIN_Y - SCR_H).max(0.0) }

    fn rect(&self, row: usize, col: usize, at: At) -> Rect {
        let style = style();
        let scroll = if at == At::Drawn { self.scroll.pos } else { self.scroll_target };
        card_row::tile_rect(col, style.margin_x, style.w + style.gap, self.rows()[row].motion.scroll_x(),
            self.top(row) + self.head(row) - scroll, (style.w, style.h))
    }

    fn field_rect(&self, at: At) -> Rect {
        let scroll = if at == At::Drawn { self.scroll.pos } else { self.scroll_target };
        Rect::new(MARGIN_X, FIELD_TOP - scroll, if self.browsing() { FIELD_W } else { PILL_W }, FIELD_H)
    }

    /// The pills over the rows: the two ways into browsing, or a browse page's search and filters.
    fn pills(&self) -> [u32; 2] { if self.browsing() { [FIELD, FILTERS] } else { [ALL_MOVIES, ALL_SHOWS] } }

    fn pill_rect(&self, elem: u32, at: At) -> Rect {
        let first = self.field_rect(at);
        if elem == self.pills()[0] { return first; }
        Rect::new(first.x + first.w + space::MD, first.y, PILL_W, FIELD_H)
    }

    /// Move the page so the shelf holding `elem` is whole; the field and the strip sit at the top.
    fn reveal(&mut self, key: FocusKey<u32>) {
        if let Some(sheet) = &mut self.sheet {
            if let Some(index) = key.elem.checked_sub(SHEET_FIRST).map(|i| i as usize).filter(|i| *i < sheet.buttons.len()) {
                sheet.reveal(index);
            }
            return;
        }
        match self.locate(key.elem) {
            Some((0, _)) => self.scroll_target = 0.0,
            Some((row, _)) => {
                let before = |n: usize| (0..n).map(|i| self.row_h(i, 0.0)).sum::<f32>();
                let origin: f32 = CONTENT_TOP + before(row);
                let content = CONTENT_TOP + before(self.rows().len() - 1) + block_h(1.0) + MARGIN_Y;
                self.scroll_target = card_row::reveal(self.scroll_target, origin + self.row_h(row, 1.0) - (SCR_H - MARGIN_Y),
                    origin - CONTENT_TOP, (content - SCR_H).max(0.0));
            }
            None => self.scroll_target = 0.0,
        }
    }

    fn keyboard<H: AppLike>(&mut self, up: bool, fx: &mut Effects<'_, H>) {
        if self.editing == up { return; }
        self.editing = up;
        if up {
            self.query = TextBuffer::new(self.query.text().to_owned(), usize::MAX);
            self.scroll_target = 0.0;
        }
        fx.push(Fx::Deliver(MachineId::Instance(self.instance), Delivery::Keyboard { up }));
        fx.invalidate(Provenance::Input);
    }

    /// Search for the field's text; empty shows everything again.
    fn submit<H: AppLike>(&mut self, fx: &mut Effects<'_, H>) {
        self.keyboard(false, fx);
        let term = self.query.text().trim().to_owned();
        if term == self.found_for && !self.failed { return; }
        self.found_for = term;
        self.scroll_target = 0.0;
        self.read(fx);
        fx.invalidate(Provenance::Input);
    }

    fn open<H: AppLike>(&mut self, elem: u32, fx: &mut Effects<'_, H>) {
        let Some((row, col)) = self.locate(elem) else { return };
        let title = self.rows()[row].titles[col].clone();
        // What the server already has opens its own page; there is nothing to ask for.
        if title.availability == Availability::Available && !title.rk.is_empty() {
            self.keyboard(false, fx);
            fx.push(Fx::App(AppFx::Content(ContentReq::Push(ContentArg::Detail { sid: self.sid, rk: title.rk }))));
            return;
        }
        if title.show {
            self.seasons_receipt = Some(self.ask(Ask::Seasons(title.tmdb), fx));
        }
        self.sheet = Some(Sheet::new(title, elem));
        fx.seat(nj_machine::machine::FocusTarget::Elem(self.key(SHEET_FIRST)));
        fx.invalidate(Provenance::Input);
    }

    fn open_waiting<H: AppLike>(&mut self, fx: &mut Effects<'_, H>) {
        let Some(title) = FROM_SEARCH.lock().unwrap_or_else(|e| e.into_inner()).take() else { return };
        self.keyboard(false, fx);
        self.seasons_receipt = title.show.then(|| self.ask(Ask::Seasons(title.tmdb), fx));
        self.sheet = Some(Sheet::new(title, FROM_SEARCH_ELEM));
        fx.seat(nj_machine::machine::FocusTarget::Elem(self.key(SHEET_FIRST)));
        fx.invalidate(Provenance::Input);
    }

    fn close<H: AppLike>(&mut self, fx: &mut Effects<'_, H>) {
        let Some(sheet) = self.sheet.take() else { return };
        if let Some(view) = sheet.filters {
            self.choices_receipt = None;
            if view.picks != self.filters {
                self.filters = view.picks;
                self.query.edit(&TextEdit::Clear);
                self.found_for.clear();
                self.scroll_target = 0.0;
                self.read(fx);
            }
            fx.seat(nj_machine::machine::FocusTarget::Elem(self.key(FILTERS)));
            fx.invalidate(Provenance::Input);
            return;
        }
        self.seasons_receipt = None;
        self.episodes_receipt = None;
        if sheet.from == FROM_SEARCH_ELEM {
            fx.seat(nj_machine::machine::FocusTarget::Elem(self.key(FIELD)));
            fx.push(Fx::App(AppFx::Content(ContentReq::MainTab(HomeTab::Search))));
        } else {
            fx.seat(nj_machine::machine::FocusTarget::Elem(self.key(sheet.from)));
        }
        fx.invalidate(Provenance::Input);
    }

    fn press<H: AppLike>(&mut self, index: usize, fx: &mut Effects<'_, H>) {
        let Some(sheet) = &mut self.sheet else { return };
        let Some(&(_, act)) = sheet.buttons.get(index) else { return };
        if act == Act::Close { return self.close(fx); }
        if sheet.filters.is_some() { return self.filter_press(act, fx); }
        if let Act::Open(n) = act { return self.show_season(Some(n), fx); }
        if act == Act::Back { return self.show_season(None, fx); }
        // One request at a time: a second press while one is on its way does nothing.
        if act == Act::Nothing || self.pending.is_some() { return; }
        let (tmdb, show) = (sheet.title.tmdb, sheet.title.show);
        let seasons: Vec<i64> = match act {
            Act::Season(n) => vec![n],
            Act::AllSeasons => sheet.seasons.iter().filter(|s| !s.availability.settled()).map(|s| s.number).collect(),
            _ => Vec::new(),
        };
        sheet.note = Note::Sending;
        let ask = if show { Ask::Show { tmdb, seasons: seasons.clone() } } else { Ask::Movie(tmdb) };
        let receipt = self.ask(ask, fx);
        self.pending = Some(Pending { tmdb, show, seasons, receipt });
        fx.invalidate(Provenance::Input);
    }

    fn activate<H: AppLike>(&mut self, elem: u32, fx: &mut Effects<'_, H>) {
        if elem >= crate::ui::dispatch::STRIP_BASE {
            let request = match HomeTab::from_strip_elem(elem) {
                Some(HomeTab::Discover) => return,
                Some(tab) => ContentReq::MainTab(tab),
                None if elem == crate::ui::dispatch::STRIP_BASE + 4 => ContentReq::Account,
                None => return,
            };
            self.keyboard(false, fx);
            fx.push(Fx::App(AppFx::Content(request)));
        } else if self.sheet.is_some() {
            if let Some(index) = elem.checked_sub(SHEET_FIRST) { self.press(index as usize, fx); }
        } else if elem == ALL_MOVIES || elem == ALL_SHOWS {
            self.enter(Some(elem == ALL_SHOWS), fx);
        } else if elem == FILTERS {
            self.open_filters(fx);
        } else if elem == FIELD {
            if self.editing { self.submit(fx); } else { self.keyboard(true, fx); }
        } else if elem == RETRY {
            self.read(fx);
            fx.invalidate(Provenance::Input);
        } else {
            self.open(elem, fx);
        }
    }

    fn tick<H: AppLike>(&mut self, t: nj_machine::machine::Tick, cx: &Cx<'_, H>, fx: &mut Effects<'_, H>) {
        self.poll(fx);
        let waiting = self.rows().is_empty() && (self.receipt.is_some() || self.page_receipt.is_some());
        self.wait.tick(waiting, t, &mut fx.present());
        let focus = cx.focus.current.filter(|key| key.entry == self.entry).and_then(|key| self.locate(key.elem));
        // Near the end of the grid: read on.
        if self.browsing() && self.more && self.page_receipt.is_none() && self.page > 0
            && focus.is_some_and(|(row, _)| row + 3 >= self.found.len())
        {
            self.next_page(fx);
        }
        let browsing = self.browsing();
        let rows = if browsing { &mut self.found } else { &mut self.shelves };
        for (i, row) in rows.iter_mut().enumerate() {
            let focused = focus.filter(|(r, _)| *r == i).map(|(_, col)| col);
            row.motion.update(row.elems.len(), focused, &style(), t.dt());
        }
        self.ground.key(None, PageGround::CARD_W, t.dt());
        let mut present = fx.present();
        nj_machine::motion::spring(&mut self.scroll.pos, &mut self.scroll.vel, self.scroll_target,
            crate::ui::consts::K_SCROLL, t, &mut present);
    }

    /// Whether the page shows a read-out in place of rows.
    fn status(&self) -> bool { self.rows().is_empty() }

    /// Whether that read-out offers *Try again*.
    fn retryable(&self) -> bool { self.sheet.is_none() && self.status() && self.receipt.is_none() && self.page_receipt.is_none() && (self.failed || self.unusable.is_some()) }

    fn status_overlay(&self, ms: u32) -> StatusOverlay<'static> {
        let band = Rect::new(0.0, CONTENT_TOP, SCR_W, SCR_H - CONTENT_TOP - MARGIN_Y);
        let why = self.unusable.map(|why| match why {
            Unusable::NotSetUp => msg::jellyfin_discover_not_set_up_c(),
            Unusable::NoAccount => msg::jellyfin_discover_no_account_c(),
        });
        if self.receipt.is_some() || self.page_receipt.is_some() {
            StatusOverlay::new(band, msg::jellyfin_discover_loading_c(), StatusKind::Working).phase(ms)
        } else if let Some(text) = why {
            StatusOverlay::new(band, text, StatusKind::Failed).action(msg::browse_action_retry_c())
        } else if self.failed {
            StatusOverlay::new(band, msg::jellyfin_discover_failed_c(), StatusKind::Failed)
                .action(msg::browse_action_retry_c())
        } else {
            StatusOverlay::new(band, msg::jellyfin_discover_nothing_c(), StatusKind::Empty)
        }
    }

    fn retry_rect(&self, measure: &dyn nj_machine::machine::Measure) -> Option<Rect> {
        self.retryable().then(|| self.status_overlay(0).action_frame_measured(measure)).flatten()
    }

    fn tile<H: AppLike>(&self, row: usize, col: usize, focused: bool, f: &mut DrawFrame<'_, '_, H>, p: Painter) {
        let model = &self.rows()[row];
        let title = &model.titles[col];
        let style = style();
        let press = if focused && f.press.scale > 0.0 { f.press.scale } else { 1.0 };
        let scale = model.motion.scale(col) * press;
        let rect = self.rect(row, col, At::Drawn).scaled(scale);
        if crate::ui::on_axis(rect.x, rect.w, SCR_W, 32.0) {
            let art = Art::Thumb { sid: self.sid.raw(), key: &title.poster, res: (342, 513) };
            let status = status_word(title.availability);
            if focused {
                let caption = status.map_or_else(|| title.year.clone(), |s| {
                    if title.year.is_empty() { s.to_owned() } else { format!("{}  ·  {s}", title.year) }
                });
                let label = TileLabel::titled(&title.name, &caption)
                    .revealed(model.motion.band_reveal())
                    .settling(model.motion.settle_lag(model.elems.len(), col, &style));
                card_row::draw_focused(p, art, rect, scale, &style, None, &label, f.measure);
            } else {
                card_row::draw_tile(p, art, rect, scale, &style, None);
            }
            if let Some(word) = status {
                let badge = Rect::new(rect.x + 10.0, rect.y + 10.0, rect.w - 20.0, 40.0);
                p.rect(badge, 20.0, theme::PANEL_TOP, theme::PANEL_BOT, 0.0);
                Label::new(c(word).as_ptr(), theme::size::CAPTION, theme::TEXT_PRIMARY)
                    .bold().h(HAlign::Center).draw(p, badge);
            }
        }
        if !f.records_stops() || self.sheet.is_some() { return; }
        let elem = model.elems[col];
        let Some(placed) = <Self as Focusable<H>>::place(self, &elem, f.cx, At::Drawn) else { return };
        f.stop(p, Stop { key: self.key(elem), rect: placed.rect, rest_rect: placed.rest_rect, clip: placed.clip,
            hover: Hover::Focus, activate: Activate::Press });
    }

    fn draw_field<H: AppLike>(&self, f: &mut DrawFrame<'_, '_, H>, p: Painter) {
        for elem in self.pills() {
            let rect = self.pill_rect(elem, At::Drawn);
            if rect.y + rect.h < 0.0 { continue; }
            let text = self.query.text();
            let label = match elem {
                ALL_MOVIES => c("All movies"),
                ALL_SHOWS => c("All TV shows"),
                FILTERS => c("Filters"),
                _ if self.editing => c(&format!("{}|{}", &text[..self.query.caret()], &text[self.query.caret()..])),
                _ if text.is_empty() => c(if self.browse == Some(true) { "Search TV shows" } else { "Search movies" }),
                _ => c(text),
            };
            let focused = self.sheet.is_none()
                && (self.editing && elem == FIELD || !self.editing && f.focus.current == Some(self.key(elem)));
            Button::new(label.as_ptr(), theme::size::BODY, rect).focused(focused).draw(&Env::inert(), p);
            if f.records_stops() && self.sheet.is_none() {
                f.stop(p, Stop { key: self.key(elem), rect, rest_rect: rect, clip: Rect::FULL, hover: Hover::Focus,
                    activate: Activate::Immediate });
            }
        }
    }

    fn draw_sheet<H: AppLike>(&self, sheet: &Sheet, f: &mut DrawFrame<'_, '_, H>, p: Painter) {
        let [r, g, b] = theme::SCRIM_BLACK_INK;
        p.rect(Rect::FULL, 0.0, [r, g, b, 0.75], [r, g, b, 0.75], 0.0);
        p.rect(PANEL, 32.0, theme::PANEL_TOP, theme::PANEL_BOT, 0.0);
        if sheet.filters.is_some() {
            TextView::new("Filters", theme::size::TITLE, theme::TEXT_PRIMARY).bold().max_lines(1)
                .with_measure(f.measure).draw(p, Rect::new(PANEL.x + PAD, PANEL.y + PAD, PANEL.w - 2.0 * PAD, 60.0));
            return self.draw_buttons(sheet, f, p);
        }
        let poster = Rect::new(PANEL.x + PAD, PANEL.y + PAD, POSTER_W, POSTER_W * 1.5);
        let style = style();
        card_row::draw_tile(p, Art::Thumb { sid: self.sid.raw(), key: &sheet.title.poster, res: (342, 513) },
            poster, 1.0, &style, None);
        let x = poster.x + poster.w + PAD;
        let w = PANEL.x + PANEL.w - PAD - x;
        let mut y = PANEL.y + PAD;
        let name = sheet.title.name.replace('\0', "");
        y += TextView::new(&name, theme::size::TITLE, theme::TEXT_PRIMARY).bold().max_lines(2)
            .with_measure(f.measure).draw(p, Rect::new(x, y, w, 120.0)) + space::SM;
        let meta = [Some(sheet.title.year.as_str()).filter(|y| !y.is_empty()), sheet.note_text()]
            .into_iter().flatten().collect::<Vec<_>>().join("  ·  ");
        if !meta.is_empty() {
            y += TextView::new(&meta, theme::size::BODY, theme::TEXT_PRIMARY).max_lines(1)
                .with_measure(f.measure).draw(p, Rect::new(x, y, w, 50.0)) + space::SM;
        }
        let overview = sheet.title.overview.replace('\0', "");
        let room = sheet.button_rect(sheet.first).y - space::MD - y;
        if !overview.is_empty() && room > 60.0 {
            TextView::new(&overview, theme::size::CAPTION, theme::TEXT_SECONDARY).max_lines(5)
                .with_measure(f.measure).draw(p, Rect::new(x, y, w, room));
        }
        self.draw_buttons(sheet, f, p);
    }

    fn draw_buttons<H: AppLike>(&self, sheet: &Sheet, f: &mut DrawFrame<'_, '_, H>, p: Painter) {
        for i in sheet.visible() {
            let rect = sheet.button_rect(i);
            let key = self.key(SHEET_FIRST + i as u32);
            Button::new(sheet.buttons[i].0.as_ptr(), theme::size::BODY, rect)
                .focused(f.focus.current == Some(key)).draw(&Env::inert(), p);
            if f.records_stops() {
                f.stop(p, Stop { key, rect, rest_rect: rect, clip: Rect::FULL, hover: Hover::Focus,
                    activate: Activate::Immediate });
            }
        }
    }
}

impl<H: AppLike> Machine<H> for DiscoverScreen {
    type Ev = ScreenEvent<H>;
    fn step(&mut self, ev: &Self::Ev, cx: &Cx<'_, H>, fx: &mut Effects<'_, H>) -> Handled {
        match ev {
            ScreenEvent::Mount => self.read(fx),
            // Back on the page: statuses have moved on.
            ScreenEvent::Enter(_) | ScreenEvent::Uncover => {
                // A browse page keeps what it has scrolled through.
                if self.receipt.is_none() && !self.browsing() { self.read(fx); }
            }
            ScreenEvent::WillLeave(_) | ScreenEvent::Unmount | ScreenEvent::Cover | ScreenEvent::Suspend => {
                self.keyboard(false, fx);
            }
            ScreenEvent::Tick(t) => {
                self.open_waiting(fx);
                self.tick(*t, cx, fx)
            }
            ScreenEvent::Activate(elem) => self.activate(*elem, fx),
            ScreenEvent::PressCommit(_) => {
                if let Some(key) = cx.focus.current.filter(|k| k.entry == self.entry) {
                    self.activate(key.elem, fx);
                }
            }
            ScreenEvent::FocusMoved { to, .. } => {
                if to.elem != FIELD { self.keyboard(false, fx); }
                self.reveal(*to);
                fx.invalidate(Provenance::Input);
            }
            ScreenEvent::Input(input) => match &input.kind {
                InputKind::SystemKeyboard(up) => {
                    let closed = self.editing && !*up;
                    self.editing = *up;
                    // The television's own Enter or Done closes the keyboard: that submits.
                    if closed { self.submit(fx); }
                    fx.invalidate(Provenance::Input);
                }
                InputKind::Text(edit) if self.editing => {
                    self.query.edit(edit);
                    fx.invalidate(Provenance::Input);
                }
                InputKind::Key { key, sym, edge, .. } if *edge != Edge::Up => {
                    if self.editing {
                        let edit = match (*key, *sym) {
                            (Key::Left, _) => Some(TextEdit::Left),
                            (Key::Right, _) => Some(TextEdit::Right),
                            (_, crate::ui::consts::SDLK_BACKSPACE) => Some(TextEdit::Backspace),
                            (_, crate::ui::consts::SDLK_CLEAR) => Some(TextEdit::Clear),
                            _ => None,
                        };
                        if let Some(edit) = edit {
                            self.query.edit(&edit);
                            fx.invalidate(Provenance::Input);
                            return Handled::Yes;
                        }
                        match *key {
                            Key::Ok => self.submit(fx),
                            Key::Back => self.keyboard(false, fx),
                            _ => return Handled::No,
                        }
                        return Handled::Yes;
                    }
                    if *key != Key::Back { return Handled::No; }
                    if self.sheet.as_ref().is_some_and(|s| s.open.is_some()) {
                        self.show_season(None, fx);
                    } else if self.sheet.as_ref().is_some_and(|s| s.filters.as_ref().is_some_and(|v| v.open.is_some())) {
                        self.filter_press(Act::Back, fx);
                    } else if self.sheet.is_some() {
                        self.close(fx);
                    } else if self.browsing() {
                        self.enter(None, fx);
                    } else {
                        fx.push(Fx::App(AppFx::Content(ContentReq::Back)));
                    }
                }
                _ => return Handled::No,
            },
            _ => return Handled::No,
        }
        Handled::Yes
    }
}

impl<H: AppLike> Focusable<H> for DiscoverScreen {
    fn groups(&self, cx: &Cx<'_, H>, out: &mut Vec<GroupSpec>) {
        // The panel holds focus alone while it is up.
        if let Some(sheet) = &self.sheet {
            out.push(GroupSpec { id: SHEET_GROUP, kind: GroupKind::Column, seat: Seat::First,
                reachable: AxisMask::BOTH, edge: [EdgeRule::Stop; 4], extent: PANEL, len: sheet.buttons.len(),
                elem: ElemKind::Bare });
            return;
        }
        let first = self.field_rect(At::SpringTarget);
        let last = self.pill_rect(self.pills()[1], At::SpringTarget);
        out.push(GroupSpec { id: FIELD_GROUP, kind: GroupKind::Row { wrap: false }, seat: Seat::First,
            reachable: AxisMask::BOTH,
            edge: [EdgeRule::Geometric, EdgeRule::Geometric, EdgeRule::Stop, EdgeRule::Stop],
            extent: Rect::new(first.x, first.y, last.x + last.w - first.x, FIELD_H), len: 2, elem: ElemKind::Bare });
        if let Some(extent) = self.retry_rect(cx.measure) {
            out.push(GroupSpec { id: STATUS_GROUP, kind: GroupKind::Free, seat: Seat::First,
                reachable: AxisMask::BOTH, edge: [EdgeRule::Stop; 4], extent, len: 1, elem: ElemKind::Bare });
        }
        for (i, row) in self.rows().iter().enumerate() {
            out.push(GroupSpec { id: row.kind.group(), kind: GroupKind::Row { wrap: false }, seat: Seat::Projected,
                reachable: AxisMask::BOTH,
                edge: [EdgeRule::Geometric, EdgeRule::Geometric, EdgeRule::Stop, EdgeRule::Stop],
                extent: self.rect(i, 0, At::SpringTarget), len: row.elems.len(), elem: ElemKind::Card });
        }
    }
    fn group_of(&self, key: &u32, _: &Cx<'_, H>) -> Option<GroupId> {
        if let Some(sheet) = &self.sheet {
            return key.checked_sub(SHEET_FIRST).filter(|i| (*i as usize) < sheet.buttons.len()).map(|_| SHEET_GROUP);
        }
        match *key {
            e if self.pills().contains(&e) => Some(FIELD_GROUP),
            RETRY => self.retryable().then_some(STATUS_GROUP),
            elem => self.locate(elem).map(|(row, _)| self.rows()[row].kind.group()),
        }
    }
    fn neighbour(&self, key: FocusKey<u32>, dir: Dir, _: &Cx<'_, H>) -> Step<u32> {
        if let Some(sheet) = &self.sheet {
            let Some(i) = key.elem.checked_sub(SHEET_FIRST) else { return Step::Edge };
            let next = match dir {
                Dir::Up => i.checked_sub(1),
                Dir::Down => Some(i + 1),
                _ => None,
            };
            return next.filter(|i| (*i as usize) < sheet.buttons.len())
                .map_or(Step::Edge, |i| Step::Move(self.key(SHEET_FIRST + i)));
        }
        let pills = self.pills();
        if let Some(i) = pills.iter().position(|p| *p == key.elem) {
            return match (dir, i) {
                (Dir::Right, 0) => Step::Move(self.key(pills[1])),
                (Dir::Left, 1) => Step::Move(self.key(pills[0])),
                _ => Step::Edge,
            };
        }
        let Some((row, col)) = self.locate(key.elem) else { return Step::Edge };
        let next = match dir {
            Dir::Left => col.checked_sub(1),
            Dir::Right => Some(col + 1),
            _ => None,
        };
        next.and_then(|col| self.rows()[row].elems.get(col)).map_or(Step::Edge, |elem| Step::Move(self.key(*elem)))
    }
    fn place(&self, key: &u32, cx: &Cx<'_, H>, at: At) -> Option<Placed> {
        let fixed = |rect: Rect, index: usize| Placed { rect, rest_rect: rect, clip: Rect::FULL, index: Some(index as u32) };
        if let Some(sheet) = &self.sheet {
            let i = key.checked_sub(SHEET_FIRST)? as usize;
            return (i < sheet.buttons.len()).then(|| fixed(sheet.button_rect(i), i));
        }
        if let Some(i) = self.pills().iter().position(|p| p == key) {
            return Some(fixed(self.pill_rect(*key, at), i));
        }
        if *key == RETRY { return Some(fixed(self.retry_rect(cx.measure)?, 0)); }
        let (row, col) = self.locate(*key)?;
        let rect = self.rect(row, col, at);
        let painted = if at == At::Drawn { rect.scaled(self.rows()[row].motion.scale(col)) } else { rect };
        let floor = widgets::TOP_BAR_BOTTOM;
        Some(Placed { rect: painted, rest_rect: rect, clip: Rect::new(0.0, floor, SCR_W, SCR_H - floor),
            index: Some(col as u32) })
    }
    fn reconcile(&self, want: FocusKey<u32>, cx: &Cx<'_, H>) -> FocusKey<u32> {
        if want.entry == self.entry && self.group_of(&want.elem, cx).is_some() { return want; }
        if self.sheet.is_some() { return self.key(SHEET_FIRST); }
        if self.retryable() { return self.key(RETRY); }
        match self.rows().first() {
            Some(row) if want.entry == self.entry && want.elem >= FIRST_ELEM => self.key(row.elems[0]),
            _ => self.key(self.pills()[0]),
        }
    }
    fn seat(&self, group: GroupId, from: Placed, _: &Cx<'_, H>) -> FocusKey<u32> {
        if group == SHEET_GROUP { return self.key(SHEET_FIRST); }
        if group == STATUS_GROUP { return self.key(RETRY); }
        let Some(row) = self.rows().iter().find(|row| row.kind.group() == group) else {
            let pills = self.pills();
            let second = from.rect.cx() > self.pill_rect(pills[1], At::SpringTarget).x;
            return self.key(pills[usize::from(second)]);
        };
        let style = style();
        let col = card_row::column_near_x(from.rect.cx(), style.margin_x, style.w + style.gap, style.w,
            row.motion.scroll_x(), row.elems.len(), from.index.unwrap_or(0) as usize);
        self.key(row.elems[col.min(row.elems.len() - 1)])
    }
}

impl<H: AppLike> Screen<H> for DiscoverScreen {
    fn name(&self) -> &'static str { NAME }
    fn strip_reachable(&self) -> bool { self.sheet.is_none() }
    fn state(&self) -> &dyn LogicalState { self }
    fn crumb(&self, _: &Cx<'_, H>) -> Option<Cow<'_, str>> { None }
    fn prepare(&mut self, _: &mut Budget, _: &Cx<'_, H>) {}
    fn draw(&mut self, f: &mut DrawFrame<'_, '_, H>) {
        nj_gfx::gfx::frame_clear(theme::CLEAR_RGB.0, theme::CLEAR_RGB.1, theme::CLEAR_RGB.2);
        let p = f.painter.alpha(f.page_alpha);
        self.ground.draw(p, Rect::FULL);
        if self.status() {
            let key = self.key(RETRY);
            self.status_overlay(self.wait.ms()).focused(f.focus.current == Some(key)).draw_measured(&Env::inert(), p, f.measure);
            if let Some(rect) = self.retry_rect(f.measure) {
                f.stop(p, Stop { key, rect, rest_rect: rect, clip: Rect::FULL, hover: Hover::Focus,
                    activate: Activate::Direct });
            }
        }
        self.draw_field(f, p);
        let focus = f.focus.current.filter(|key| key.entry == self.entry && self.sheet.is_none())
            .and_then(|key| self.locate(key.elem));
        for (i, row) in self.rows().iter().enumerate() {
            let shelf = self.top(i) - self.scroll.pos;
            if !crate::ui::on_axis(shelf, self.row_h(i, row.motion.band_expand()), SCR_H, 0.0) { continue; }
            let heading = if !self.browsing() { row.kind.title().to_owned() } else if i == 0 { self.heading() } else { String::new() };
            if !heading.is_empty() {
                card_row::draw_heading(p, &heading, "", MARGIN_X, shelf - row.motion.lift(), f32::INFINITY, f.measure);
            }
            let focused = focus.filter(|(r, _)| *r == i).map(|(_, col)| col);
            for col in (0..row.elems.len()).filter(|col| Some(*col) != focused) {
                self.tile(i, col, false, f, p);
            }
            if let Some(col) = focused {
                self.tile(i, col, true, f, p);
            }
        }
        if let Some(sheet) = &self.sheet {
            self.draw_sheet(sheet, f, p);
        }
    }
    fn render(&self) -> RenderStrategy { RenderStrategy::Page }
    fn redraw_focused(&self, f: &mut DrawFrame<'_, '_, H>, focus: Option<FocusKey<u32>>) {
        if self.sheet.is_some() { return; }
        let Some((row, col)) = focus.filter(|key| key.entry == self.entry).and_then(|key| self.locate(key.elem)) else { return };
        let p = f.painter.alpha(f.page_alpha);
        self.tile(row, col, true, f, p);
    }
    fn links(&self, out: &mut Vec<Link>) {
        use crate::ui::containers::tabs::STRIP;
        if self.sheet.is_some() { return; }
        let mut both = |a: GroupId, b: GroupId| {
            out.push(Link { from: a, dir: Dir::Down, to: b });
            out.push(Link { from: b, dir: Dir::Up, to: a });
        };
        both(STRIP, FIELD_GROUP);
        if self.status() && self.receipt.is_none() && self.page_receipt.is_none() && (self.failed || self.unusable.is_some()) {
            both(FIELD_GROUP, STATUS_GROUP);
        }
        if let Some(first) = self.rows().first() {
            both(FIELD_GROUP, first.kind.group());
        }
        for pair in self.rows().windows(2) {
            both(pair[0].kind.group(), pair[1].kind.group());
        }
    }
    fn as_any(&self) -> Option<&dyn std::any::Any> { Some(self) }
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> { Some(self) }
}

impl LogicalState for DiscoverScreen {
    fn write(&self, c: &mut Canon) {
        c.u32(u32::from(self.sid.raw())).str(self.query.text()).str(&self.found_for)
            .u32(self.browse.map_or(0, |show| u32::from(show) + 1)).str(&format!("{:?}", self.filters)).bool(self.editing)
            .bool(self.receipt.is_some()).bool(self.pending.is_some())
            .u32(self.unusable.map_or(0, |u| u as u32 + 1)).u32(self.next_elem);
        c.seq(self.rows().len());
        for row in self.rows() {
            c.u32(row.kind.ordinal()).seq(row.elems.len());
            for elem in &row.elems { c.u32(*elem); }
            c.seq(row.titles.len());
            for t in &row.titles { c.u64(t.tmdb as u64).u32(t.availability.ordinal()); }
            row.motion.write_motion(c);
        }
        match &self.sheet {
            None => { c.u64(0); }
            Some(sheet) => {
                c.u64(sheet.title.tmdb as u64).bool(sheet.title.show).seq(sheet.seasons.len());
                for s in &sheet.seasons { c.u64(s.number as u64).u32(s.availability.ordinal()); }
                c.u32(sheet.note as u32);
            }
        }
        c.f32(self.scroll.pos).f32(self.scroll.vel).f32(self.scroll_target);
        self.ground.write_motion(c);
    }
    fn probe(&self, out: &mut String) {
        out.push_str(&format!("discover sid={} browsing={} busy={} failed={} sheet={} rows={}", self.sid.raw(),
            self.browsing(), self.receipt.is_some(), self.failed, self.sheet.is_some(),
            self.rows().iter().map(|row| row.elems.len().to_string()).collect::<Vec<_>>().join(",")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screen() -> DiscoverScreen { DiscoverScreen::new(EntryId(3), InstanceId(3), ServerId::UNSET) }

    fn title(tmdb: i64, show: bool, availability: Availability) -> Title {
        Title { tmdb, show, name: format!("t{tmdb}"), availability, ..Title::default() }
    }

    fn acts(sheet: &Sheet) -> Vec<Act> { sheet.buttons.iter().map(|(_, act)| *act).collect() }

    #[test]
    fn a_shelf_that_was_not_read_keeps_its_titles_and_their_keys() {
        let mut s = screen();
        s.land(Some(Answer::Shelves(Shelves { trending: Some(vec![title(1, false, Availability::Missing)]),
            ..Shelves::default() })));
        let elem = s.shelves[0].elems[0];
        s.land(Some(Answer::Shelves(Shelves { movies: Some(vec![title(2, false, Availability::Missing)]),
            ..Shelves::default() })));
        assert_eq!(s.shelves.len(), 2);
        assert_eq!(s.shelves[0].elems, [elem]);
    }

    #[test]
    fn a_movie_offers_a_request_only_until_it_is_asked_for() {
        let _lock = nj_base::testlock::serial();
        assert_eq!(acts(&Sheet::new(title(1, false, Availability::Missing), 0)), [Act::Movie, Act::Close]);
        assert_eq!(acts(&Sheet::new(title(1, false, Availability::Requested), 0)), [Act::Close]);
    }

    #[test]
    fn an_accepted_request_marks_the_shelves_and_the_seasons() {
        let _lock = nj_base::testlock::serial();
        let mut s = screen();
        s.land(Some(Answer::Shelves(Shelves { shows: Some(vec![title(7, true, Availability::Missing)]),
            ..Shelves::default() })));
        s.sheet = Some(Sheet::new(s.shelves[0].titles[0].clone(), s.shelves[0].elems[0]));
        s.land_seasons(Some(Answer::Seasons { tmdb: 7, seasons: Some(vec![
            Season { number: 1, episodes: 8, availability: Availability::Available },
            Season { number: 2, episodes: 8, availability: Availability::Missing },
        ]) }));
        assert_eq!(acts(s.sheet.as_ref().unwrap()), [Act::AllSeasons, Act::Open(1), Act::Open(2), Act::Close]);
        let (_tx, receipt) = mpsc::channel();
        s.land_request(Pending { tmdb: 7, show: true, seasons: vec![2], receipt },
            Some(Answer::Requested { tmdb: 7, outcome: Outcome::Sent }));
        assert_eq!(s.shelves[0].titles[0].availability, Availability::Requested);
        assert_eq!(acts(s.sheet.as_ref().unwrap()), [Act::Open(1), Act::Open(2), Act::Close]);
    }

    #[test]
    fn a_browse_page_lays_its_pages_out_six_to_a_row() {
        let mut s = screen();
        s.browse = Some(false);
        s.grow((1..=8).map(|i| title(i, false, Availability::Missing)).collect());
        // The next page repeats a title and fills the last row first.
        s.grow((8..=14).map(|i| title(i, false, Availability::Missing)).collect());
        assert_eq!(s.found.iter().map(|r| r.titles.len()).collect::<Vec<_>>(), [6, 6, 2]);
        assert_eq!(s.locate(s.found[2].elems[1]), Some((2, 1)));
        assert_ne!(s.found[0].kind.group(), s.found[1].kind.group());
        assert_eq!(s.pills(), [FIELD, FILTERS]);
    }
}

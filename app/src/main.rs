//! Guillam for macOS: your Spaces and pages, read and edited through the Notes
//! server's JSON API.
//!
//! A page edits in place in a rich editor that offers only what Markdown can
//! say, so pages stay plain Markdown on the server. Blocks it can't show
//! that way (images, tables, code with a language…) render as objects, and a
//! click edits their Markdown source. Edits save a moment after typing stops
//! and when the editor loses focus; ⌘S also saves a version. Images upload by
//! drag and drop, paste or Insert image.
//!
//! ⌘K finds a page or runs an action (`palette`), ⌘[ and ⌘] go back and
//! forward, ⌃⌥T adds a to-do from any app, and archiving or moving offers
//! Undo for a few seconds instead of asking first. The app reopens on the
//! page it last showed.
//!
//! On iOS, and with NOTES_PHONE=1, it is the iPhone app instead (`phone`).
//!
//! `cargo run -p notes-app` opens the window. Headless, with sample data:
//! `cargo run -p notes-app -- --snap out.png --scene page`.

#![forbid(unsafe_code)]

mod api;
mod doc;
mod guillam;
mod outline;
mod palette;
mod pending;
mod phone;
mod rich;
mod slash;
mod table;
mod view;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use rune::{
    AppSpec, Block, Chrome, ClipboardContent, Image, ImageCache, Key, KeyEvent, TextEdit, Tx, Waker,
};
use rune_kit::shell::PaneState;

use api::{Api, Edit, Me, Page, PageSummary, Space};
use doc::Todo;
use outline::Travel;
use rich::Base;
use slash::{Action, Trigger};
use table::Table;

/// Seconds after typing stops before a run saves.
const SAVE_AFTER: f64 = 1.2;
/// A `changed` time that is always due: save as soon as nothing else is saving.
const NOW: f64 = -1e9;

/// Something that loads, and what came of it.
pub enum Load<T> {
    Loading,
    Ready(T),
    Failed(String),
}

pub enum Phase {
    /// Looking for a saved session.
    Starting,
    SignedOut {
        error: Option<String>,
    },
    /// Waiting for the browser; the URL once it's been opened.
    SigningIn {
        url: Option<String>,
    },
    SignedIn,
}

/// What background work sends back to the UI thread.
enum Msg {
    Restored(Option<Arc<Api>>),
    SignInOpened(String),
    SignedIn(Result<Arc<Api>, String>),
    Spaces(Result<(Me, Vec<Space>), api::Error>),
    Pages(String, Result<Vec<PageSummary>, api::Error>),
    Page(String, String, Result<Page, api::Error>),
    Guillam(u64, Result<guillam::Reply, api::Error>),
    /// A page changed by Guillam, only while still showing the same version.
    ChangedPage(String, String, Result<Page, api::Error>),
    /// A save's result: the run it came from (`None`: an object's source),
    /// the block before that run, and the blocks it wrote.
    Saved {
        space: String,
        page: String,
        run: Option<usize>,
        anchor: Option<String>,
        sent: Vec<String>,
        renamed: bool,
        result: Result<Page, api::Error>,
    },
    Version(Result<Option<String>, api::Error>),
    /// A conversion's result: the page and the format asked for.
    Converted {
        space: String,
        page: String,
        to: String,
        result: Result<Page, api::Error>,
    },
    Created(String, Result<Page, api::Error>),
    /// A Space home's archived topics and the to-dos on its pages.
    Home(
        String,
        Result<(Vec<PageSummary>, Vec<api::SpaceTodos>), api::Error>,
    ),
    /// A topic renamed, archived or restored from its Space's home.
    TopicChanged(String, Result<Page, api::Error>),
    /// A page moved: its Space, its path before, what the Undo notice says
    /// (`None`: it was an undo), and the page.
    Moved {
        space: String,
        from: String,
        notice: Option<String>,
        result: Result<Page, api::Error>,
    },
    /// A topic archived: its Space and ID, what the Undo notice says, and
    /// whether the server took it.
    Archived {
        space: String,
        id: String,
        notice: String,
        result: Result<Page, api::Error>,
    },
    /// Page text searched from the palette: the query and its hits.
    Searched(String, Result<Vec<api::SearchHit>, api::Error>),
    /// A to-do added from quick capture: its text, and where it went.
    TodoAdded(String, Result<api::AddedTodo, api::Error>),
    /// An attachment's bytes, by its source as written (`att:<id>`).
    Attachment(String, Result<Vec<u8>, api::Error>),
    Uploaded {
        space: String,
        page: String,
        names: Vec<String>,
        failed: Option<String>,
        result: Result<Page, api::Error>,
    },
}

/// A stretch of the page shown.
pub enum Segment {
    /// Blocks the rich editor can show, in one editor.
    Run(Run),
    /// A block it can't: drawn as Markdown; a click edits its source.
    Object(api::Block),
    /// A rich table, edited cell by cell.
    Table(Table),
}

impl Segment {
    /// Its first block's ID, if it has one on the server yet.
    pub fn first_id(&self) -> Option<&str> {
        match self {
            Segment::Run(run) => run.base.first().map(|b| b.id.as_str()),
            Segment::Object(b) => Some(&b.id),
            Segment::Table(t) => Some(t.id()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableOp {
    RowAbove,
    RowBelow,
    ColLeft,
    ColRight,
    RemoveRow,
    RemoveCol,
    Remove,
    /// The focused column's alignment: `left`, `center`, `right`; the one
    /// it has already clears it.
    Align(&'static str),
}

/// A table asked for with `/table`, shown at once while the server adds it.
pub struct TableDue {
    /// The tables the page had, so the new one can be told apart.
    known: HashSet<String>,
    /// The segment it shows after until it lands.
    pub after: usize,
    /// What's typed into its first cell meanwhile.
    pub first: TextEdit,
}

/// What's dragged to reorder a page: a block's ID.
pub struct Moving(pub Vec<String>);

/// Edits that wait for every unsaved change to land, so the blocks they
/// name are the server's.
enum Queued {
    /// Blocks in page order, the first going after `after` and each of
    /// the rest after the one before it.
    Move {
        blocks: Vec<String>,
        after: Option<String>,
    },
    /// A new table after the block at the caret.
    Table,
}

/// Consecutive blocks in one rich editor.
pub struct Run {
    /// Its editor's key (`run/<key>`), stable while the run lives.
    pub key: usize,
    pub edit: TextEdit,
    /// Whether it holds rich blocks (JSON) rather than Markdown ones.
    rich: bool,
    /// The blocks on the server it was loaded from, or last saved as.
    base: Vec<Base>,
    /// When it last changed without being sent since.
    changed: Option<f64>,
}

impl Run {
    /// Its blocks as written: canonical Markdown, or rich block contents.
    fn written(&self) -> Vec<String> {
        if self.rich {
            return doc::written(&self.edit);
        }
        rich::groups(&rich::Doc::of(&self.edit))
            .into_iter()
            .map(|g| g.text)
            .collect()
    }

    /// Keeps to-dos and links in order after a change.
    fn settle(&mut self, travel: Option<Travel>) {
        if self.rich {
            outline::settle(&mut self.edit, travel);
        } else {
            outline::link_addresses(&mut self.edit);
        }
    }

    /// The lines each of its blocks covers, in order.
    fn block_lines(&self) -> Vec<std::ops::Range<usize>> {
        let lines = rich::Doc::of(&self.edit);
        if self.rich {
            doc::blocks_of(&lines).into_iter().map(|(_, l)| l).collect()
        } else {
            rich::groups(&lines).into_iter().map(|g| g.lines).collect()
        }
    }
}

/// A page named in the sidebar before it's created: in `space`, under the
/// page at path `parent` (or at the top).
pub struct Naming {
    pub space: String,
    pub parent: Option<String>,
    pub edit: TextEdit,
}

/// A page dragged in the sidebar: dropped on another page it moves inside
/// it, and dropped on its Space's header it moves to the top. The pages
/// under it go with it.
pub struct PageDrag {
    pub space: String,
    pub id: String,
    pub path: String,
}

/// A Space's home page, shown instead of a page: its topics (top-level
/// pages) with what they hold, to rename, archive and restore.
#[derive(Default)]
pub struct Home {
    pub space: String,
    /// Its archived topics, once loaded.
    pub archived: Option<Vec<PageSummary>>,
    /// Open to-dos by topic (top-level path segment), once loaded.
    pub todos: Option<HashMap<String, usize>>,
    /// Topics showing their pages.
    pub open: HashSet<String>,
    /// The topic whose menu is open.
    pub menu: Option<String>,
    /// A topic being renamed, and its name field.
    pub renaming: Option<(String, TextEdit)>,
    /// Whether the archived topics show.
    pub show_archived: bool,
}

/// Somewhere the window shows: a page, or a Space's home.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Place {
    Page(String, String),
    Home(String),
}

/// What the window gives its room to, kept on this Mac. Chat and the page sit
/// side by side when the window has room; otherwise `front` shows on its own.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub struct Desk {
    pub both: bool,
    pub front: Front,
    /// Chat's share of the width the two have between them.
    pub share: f32,
    /// The sidebar's width.
    pub sidebar: f32,
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum Front {
    Chat,
    Page,
}

impl Default for Desk {
    fn default() -> Desk {
        Desk {
            both: true,
            front: Front::Chat,
            share: 0.5,
            sidebar: 260.0,
        }
    }
}

/// Seconds after the desk last changed before it's written down.
const DESK_AFTER: f64 = 0.5;

/// How long an Undo notice shows, as the iPhone app's does.
const UNDO_FOR: f64 = 6.0;

/// Something just done that Undo takes back, while its notice shows.
pub struct Undo {
    /// "Archived “Pymble first term” with 3 pages and 2 to-dos".
    pub notice: String,
    pub action: UndoAction,
    /// When the notice goes; set on the first poll after it appears.
    due: Option<f64>,
    /// The pointer is over it, so it stays.
    held: bool,
}

pub enum UndoAction {
    Restore {
        space: String,
        id: String,
    },
    MoveBack {
        space: String,
        id: String,
        path: String,
    },
    /// To-dos ticked with the one they're under: their run and checkboxes.
    Untick {
        run: usize,
        pills: Vec<String>,
    },
}

/// Quick capture: a to-do field that files to the topic shown, or the
/// To-dos page when no topic is.
pub struct Capture {
    pub edit: TextEdit,
    /// The topic page it adds to (Space, ID, title).
    pub topic: Option<(String, String, String)>,
    /// What it added this time, newest last, and what failed.
    pub added: Vec<String>,
    pub error: Option<String>,
}

/// The page a phone or the assistant files a to-do on when it has no topic.
pub const INBOX: &str = "to-dos";

/// A follow-up already has a Sydney wall time. Midnight UTC keeps its date.
fn followup_time(due: &str) -> String {
    let Some((day, time)) = due.split_once(' ') else {
        return due.to_owned();
    };
    let Some((hour, minute)) = time.split_once(':') else {
        return due.to_owned();
    };
    let Ok(hour @ 0..=23) = hour.parse::<u8>() else {
        return due.to_owned();
    };
    let date = sydney_date(&format!("{day}T00:00:00Z"), this_year());
    let period = if hour < 12 { "am" } else { "pm" };
    let hour = (hour + 11) % 12 + 1;
    if minute == "00" {
        format!("{date}, {hour}{period} Sydney")
    } else {
        format!("{date}, {hour}:{minute}{period} Sydney")
    }
}

/// "29 Dec" for a UTC timestamp, in Sydney time, with the year when it isn't
/// `this_year`. Sydney is UTC+11 from the first Sunday in October to the
/// first Sunday in April (changing at 2am and 3am local time), else UTC+10.
pub fn sydney_date(iso: &str, this_year: i64) -> String {
    let num = |r: std::ops::Range<usize>| iso.get(r).and_then(|v| v.parse::<i64>().ok());
    let (Some(y), Some(m), Some(d), Some(h)) = (num(0..4), num(5..7), num(8..10), num(11..13))
    else {
        return iso.get(..10).unwrap_or(iso).to_string();
    };
    // The first Sunday of a month (1970-01-01 was a Thursday).
    let first_sunday = |y: i64, m: i64| {
        let first = days_from_civil(y, m, 1);
        first + (3 - first).rem_euclid(7)
    };
    // In UTC hours since the epoch: daylight saving ends at 16:00 UTC on the
    // Saturday before April's first Sunday, and starts at 16:00 UTC on the
    // Saturday before October's.
    let hour = days_from_civil(y, m, d) * 24 + h;
    let ends = (first_sunday(y, 4) - 1) * 24 + 16;
    let starts = (first_sunday(y, 10) - 1) * 24 + 16;
    let offset = if hour < ends || hour >= starts {
        11
    } else {
        10
    };
    let (y, m, d) = civil_from_days((hour + offset).div_euclid(24));
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let month = MONTHS[(m - 1) as usize];
    if y == this_year {
        format!("{d} {month}")
    } else {
        format!("{d} {month} {y}")
    }
}

/// Days since 1970-01-01 (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = z.div_euclid(146097);
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + if m <= 2 { 1 } else { 0 }, m, d)
}

/// The year now in Sydney (near enough at New Year).
pub fn this_year() -> i64 {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64);
    civil_from_days((secs + 11 * 3600).div_euclid(86400)).0
}

/// A page path segment for `name`: lowercase letters and digits joined by
/// single hyphens (`spec/page-format.md`), unlike any in `taken`.
fn slug(name: &str, taken: &HashSet<&str>, parent: Option<&str>) -> String {
    let mut base = String::new();
    for c in name.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            base.push(c);
        } else if !base.is_empty() && !base.ends_with('-') {
            base.push('-');
        }
    }
    let mut base: String = base.trim_end_matches('-').chars().take(56).collect();
    base = base.trim_end_matches('-').to_string();
    if base.is_empty() {
        base = "page".into();
    }
    let full = |seg: &str| parent.map_or(seg.to_string(), |p| format!("{p}/{seg}"));
    let mut seg = base.clone();
    let mut n = 2;
    while taken.contains(full(&seg).as_str()) {
        seg = format!("{base}-{n}");
        n += 1;
    }
    full(&seg)
}

/// An object's Markdown source being edited.
pub struct Editing {
    pub id: String,
    original: String,
    pub edit: TextEdit,
}

/// A file to upload.
pub enum Source {
    File(PathBuf),
    Png(Vec<u8>),
}

pub struct State {
    pub phase: Phase,
    pub server: TextEdit,
    pub me: Option<Me>,
    pub spaces: Load<Vec<Space>>,
    pub pages: HashMap<String, Load<Vec<PageSummary>>>,
    pub collapsed: HashSet<String>,
    /// The page shown: its Space and page ID.
    pub selected: Option<(String, String)>,
    pub page: Option<Load<Page>>,
    pub segments: Vec<Segment>,
    pub editing: Option<Editing>,
    /// The run the formatting bar acts on: the one last focused.
    pub active: Option<usize>,
    /// The URL being typed for a link, while the link field is open.
    pub link: Option<TextEdit>,
    /// Where the selection's line was when the link field opened (its y in
    /// the run and height), so the field stays there.
    pub link_at: Option<(f32, f32)>,
    /// The page's title, when the page doesn't start with it as a heading.
    pub title: TextEdit,
    /// Saves on their way to the server.
    pub saving: usize,
    /// ⌘S: save a version once every edit has landed.
    version_due: bool,
    /// Convert the page shown to this format (and whether to force it)
    /// once every edit has landed.
    convert_due: Option<(String, bool)>,
    /// Why converting to simple was refused: what it would lose.
    pub convert_refused: Option<String>,
    /// The page changed on the server since the segments were built.
    stale: bool,
    /// A new page is being created; another press waits for it.
    creating: bool,
    /// A page being named in the sidebar before it's created.
    pub naming: Option<Naming>,
    /// The Space home shown instead of a page.
    pub home: Option<Home>,
    /// ⌘K's palette, while it's open.
    pub palette: Option<palette::Palette>,
    /// The Undo notice showing.
    pub undo: Option<Undo>,
    /// Quick capture, while it's open.
    pub capture: Option<Capture>,
    guillam: guillam::Panel,
    /// Places shown before this one, oldest first, and those gone back from.
    pub back: Vec<Place>,
    pub ahead: Vec<Place>,
    /// Going back or forward, which mustn't add to either list.
    traveling: bool,
    /// Where the place shown is kept, so the app reopens there (not in
    /// headless runs), and the place to reopen once its Space has loaded.
    place_file: Option<PathBuf>,
    reopen: Option<Place>,
    /// The row picked in the `/` menu or `[[` picker.
    pub menu_sel: usize,
    /// Where Escape closed a menu (its run and where its query starts), so
    /// it stays closed while that query is typed on.
    menu_closed: Option<(usize, usize)>,
    /// The key being handled is undo or redo.
    travel: Option<Travel>,
    /// A page link was clicked: open the page once unsaved edits have landed.
    open_due: Option<(String, String)>,
    queued: Vec<Queued>,
    pub table_due: Option<TableDue>,
    /// The table whose cell was focused last; it shows its controls.
    pub table_active: Option<String>,
    /// Where a dragged page would go: a Space, and the page it would go
    /// inside (`None`: the top of the Space).
    pub page_drop: Option<(String, Option<String>)>,
    /// Where a dragged block would land: a segment, and whether below it.
    pub drop_hint: Option<(usize, bool)>,
    /// A text block's grip under the pointer (its run, y and line height):
    /// pressing it blurs the run, so it stays where it was until the drag ends.
    pub grip_held: Option<(usize, f32, f32)>,
    /// The last save's outcome, shown above the page.
    pub notice: Option<String>,
    /// Files uploading.
    pub uploads: Vec<String>,
    /// Decoded images, by source as written (`att:<id>`).
    pub images: HashMap<String, Image>,
    requested: HashSet<String>,
    /// Images still decoding.
    decoding: HashSet<String>,
    cache: Option<ImageCache>,
    /// An element to focus on the next poll.
    focus_due: Option<String>,
    next_key: usize,
    /// What an editor binds to when its target is gone.
    pub(crate) scratch: TextEdit,
    pub sidebar: PaneState,
    pub desk: Desk,
    /// Where the desk is kept (not in headless runs), as last seen, and when
    /// to write it.
    desk_file: Option<PathBuf>,
    desk_seen: Desk,
    desk_due: Option<f64>,
    api: Option<Arc<Api>>,
    send: Sender<Msg>,
    receive: Receiver<Msg>,
    waker: Option<Waker>,
}

fn init() -> State {
    // The server to sign in to: NOTES_SERVER when the app starts, else
    // NOTES_PUBLIC_URL when it was built (the Amp project sets it), else
    // typed in. The repo holds no deployment hostnames.
    let server = std::env::var("NOTES_SERVER")
        .ok()
        .or(option_env!("NOTES_PUBLIC_URL").map(String::from))
        .unwrap_or_default();
    let (send, receive) = channel();
    State {
        phase: Phase::Starting,
        server: TextEdit::new(server),
        me: None,
        spaces: Load::Loading,
        pages: HashMap::new(),
        collapsed: HashSet::new(),
        selected: None,
        page: None,
        segments: Vec::new(),
        editing: None,
        active: None,
        link: None,
        link_at: None,
        title: TextEdit::default(),
        saving: 0,
        version_due: false,
        convert_due: None,
        convert_refused: None,
        stale: false,
        creating: false,
        naming: None,
        menu_sel: 0,
        menu_closed: None,
        travel: None,
        open_due: None,
        queued: Vec::new(),
        table_due: None,
        table_active: None,
        page_drop: None,
        home: None,
        palette: None,
        undo: None,
        capture: None,
        guillam: guillam::Panel::new(),
        back: Vec::new(),
        ahead: Vec::new(),
        traveling: false,
        place_file: None,
        reopen: None,
        drop_hint: None,
        grip_held: None,
        notice: None,
        uploads: Vec::new(),
        images: HashMap::new(),
        requested: HashSet::new(),
        decoding: HashSet::new(),
        cache: None,
        focus_due: None,
        next_key: 0,
        scratch: TextEdit::default(),
        sidebar: PaneState::new(Desk::default().sidebar).range(180.0, 480.0),
        desk: Desk::default(),
        desk_file: None,
        desk_seen: Desk::default(),
        desk_due: None,
        api: None,
        send,
        receive,
        waker: None,
    }
}

impl State {
    /// Runs `work` off the UI thread; its message lands in `poll`.
    fn spawn(&self, work: impl FnOnce() -> Msg + Send + 'static) {
        let send = self.send.clone();
        let waker = self.waker.clone();
        rune::task::spawn("notes-api", move || {
            send.send(work()).ok();
            if let Some(wake) = waker {
                wake();
            }
        })
        .ok();
    }

    /// Runs a call on the signed-in session off the UI thread.
    fn call(&self, work: impl FnOnce(&Api) -> Msg + Send + 'static) {
        if let Some(api) = self.api.clone() {
            self.spawn(move || work(&api));
        }
    }

    pub fn sign_in(&mut self) {
        if matches!(self.phase, Phase::SigningIn { .. }) {
            return;
        }
        let server = match api::normalize_server(&self.server.text) {
            Ok(server) => server,
            Err(error) => {
                self.phase = Phase::SignedOut { error: Some(error) };
                return;
            }
        };
        self.phase = Phase::SigningIn { url: None };
        let (send, waker) = (self.send.clone(), self.waker.clone());
        self.spawn(move || {
            let result = Api::sign_in(&server, |url| {
                send.send(Msg::SignInOpened(url.to_string())).ok();
                if let Some(wake) = waker {
                    wake();
                }
            });
            Msg::SignedIn(result.map(Arc::new).map_err(|e| e.to_string()))
        });
    }

    pub fn sign_out(&mut self, error: Option<String>) {
        self.spawn(|| {
            Api::sign_out();
            Msg::Restored(None)
        });
        let cache = self.cache.take();
        *self = State {
            phase: Phase::SignedOut { error },
            server: TextEdit::new(self.server.text.clone()),
            cache,
            ..self.fresh()
        };
    }

    /// An empty state sharing this one's channel and waker.
    fn fresh(&self) -> State {
        let (send, receive) = channel();
        State {
            send,
            receive,
            waker: self.waker.clone(),
            place_file: self.place_file.clone(),
            // How the window is laid out is the Mac's, not the account's.
            sidebar: self.sidebar,
            desk: self.desk,
            desk_file: self.desk_file.clone(),
            desk_seen: self.desk_seen,
            desk_due: self.desk_due,
            ..init()
        }
    }

    /// Brings the page forward after something opens it: beside the chat, or
    /// in its place when the window is narrow.
    pub fn reveal_page(&mut self) {
        if self.desk.front == Front::Chat {
            self.desk.both = true;
        }
        self.desk.front = Front::Page;
    }

    /// Gives the chat the whole window.
    pub fn show_chat_alone(&mut self) {
        self.desk.both = false;
        self.desk.front = Front::Chat;
    }

    pub fn show_page_alone(&mut self) {
        self.desk.both = false;
        self.desk.front = Front::Page;
    }

    /// Writes the desk down once it has settled; dragging changes it often.
    fn keep_desk(&mut self, clock: f64, tx: &mut Tx) {
        self.desk.sidebar = self.sidebar.width();
        if self.desk != self.desk_seen {
            self.desk_seen = self.desk;
            self.desk_due = Some(clock + DESK_AFTER);
        }
        let Some(due) = self.desk_due else {
            return;
        };
        if clock < due {
            tx.wake_at(due);
            return;
        }
        self.desk_due = None;
        if let Some(path) = &self.desk_file
            && let Ok(json) = serde_json::to_vec(&self.desk)
        {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).ok();
            }
            std::fs::write(path, json).ok();
        }
    }

    /// Loads the Spaces, then each Space's pages, and the page shown again.
    pub fn reload(&mut self) {
        self.spaces = Load::Loading;
        self.call(|api| Msg::Spaces(api.me().and_then(|me| Ok((me, api.spaces()?)))));
        if let Some((space, page)) = self.selected.clone() {
            self.select(space, page);
        }
    }

    pub fn select(&mut self, space: String, page: String) {
        self.open_due = None;
        self.arrive(Place::Page(space.clone(), page.clone()));
        self.finish_edit();
        self.home = None;
        self.notice = None;
        self.selected = Some((space, page));
        self.segments.clear();
        self.active = None;
        self.link = None;
        self.convert_due = None;
        self.convert_refused = None;
        self.load_page();
    }

    /// Loads the page shown from the server.
    fn load_page(&mut self) {
        let Some((space, page)) = self.selected.clone() else {
            return;
        };
        self.page = Some(Load::Loading);
        self.call(move |api| {
            let result = api.page(&space, &page);
            Msg::Page(space, page, result)
        });
    }

    fn load_pages(&self, space: String) {
        self.call(move |api| {
            let result = api.pages(&space);
            Msg::Pages(space, result)
        });
    }

    /// Whether the caller may edit in this Space (owner or editor).
    pub fn can_edit_in(&self, space: &str) -> bool {
        matches!(&self.spaces, Load::Ready(spaces)
            if spaces.iter().any(|s| s.id == space && s.role != "viewer"))
    }

    /// Whether the page shown can be edited.
    pub fn can_edit(&self) -> bool {
        matches!(self.page, Some(Load::Ready(_)))
            && self
                .selected
                .as_ref()
                .is_some_and(|(space, _)| self.can_edit_in(space))
    }

    /// Splits the page shown into runs of richly editable blocks and objects,
    /// keeping a run (its editor, caret and undo) whose content already
    /// matches the server's.
    pub fn rebuild(&mut self) {
        self.stale = false;
        let Some(Load::Ready(page)) = &self.page else {
            self.segments.clear();
            return;
        };
        if !self.title.focused {
            self.title = TextEdit::new(page.title.clone());
        }
        let rich_page = page.is_rich();
        let mut parts: Vec<Result<Vec<Base>, api::Block>> = Vec::new();
        let mut last: Option<&api::Block> = None;
        for block in &page.blocks {
            let base = if rich_page {
                doc::editable(block).then(|| doc::base_of(block))
            } else {
                rich::canonical(&block.text).map(|canon| Base {
                    id: block.id.clone(),
                    text: block.text.clone(),
                    canon,
                    rev: 0,
                })
            };
            let Some(base) = base else {
                parts.push(Err(block.clone()));
                last = Some(block);
                continue;
            };
            // Blocks side by side that would merge in one editor (two lists of
            // one kind, two code blocks) go in separate ones.
            let apart = |run: &Vec<Base>| match (rich_page, last) {
                (true, Some(prev)) => doc::stay_apart(prev, block),
                _ => rich::stay_apart(&run.last().expect("not empty").canon, &base.canon),
            };
            match parts.last_mut() {
                Some(Ok(run)) if apart(run) => run.push(base),
                _ => parts.push(Ok(vec![base])),
            }
            last = Some(block);
        }
        // Somewhere to type after the last object, or on an empty page.
        if !matches!(parts.last(), Some(Ok(_))) {
            parts.push(Ok(Vec::new()));
        }
        let mut old: Vec<Run> = Vec::new();
        let mut old_tables: Vec<Table> = Vec::new();
        for segment in std::mem::take(&mut self.segments) {
            match segment {
                Segment::Run(run) => old.push(run),
                Segment::Table(t) => old_tables.push(t),
                Segment::Object(_) => {}
            }
        }
        let mut srcs = Vec::new();
        for part in parts {
            let segment = match part {
                // A table keeps its editors (and focus) while it holds what
                // the server has, or has changes still to send.
                Err(block) if block.kind() == "table" => {
                    match old_tables.iter().position(|t| {
                        t.id() == block.id && (t.changed.is_some() || t.same_as(&block))
                    }) {
                        Some(i) => {
                            let mut t = old_tables.remove(i);
                            t.block = block;
                            Segment::Table(t)
                        }
                        None => Segment::Table(Table::of(&block)),
                    }
                }
                Err(block) => {
                    srcs.extend(attachment_srcs(&block.text));
                    if let Some(att) = block.rest.get("attachment").and_then(|a| a.as_str()) {
                        srcs.push(format!("att:{att}"));
                    }
                    Segment::Object(block)
                }
                Ok(base) => {
                    let canon: Vec<String> = base.iter().map(|b| b.canon.clone()).collect();
                    let run = match old
                        .iter()
                        .position(|r| r.rich == rich_page && r.written() == canon)
                    {
                        Some(i) => Run {
                            base,
                            ..old.remove(i)
                        },
                        None => {
                            self.next_key += 1;
                            let edit = if rich_page {
                                let contents: Vec<serde_json::Value> = canon
                                    .iter()
                                    .map(|c| serde_json::from_str(c).unwrap_or_default())
                                    .collect();
                                doc::editor(&doc::doc_of(&contents))
                            } else {
                                rich::doc_of(&canon).editor()
                            };
                            Run {
                                key: self.next_key,
                                edit,
                                rich: rich_page,
                                base,
                                changed: None,
                            }
                        }
                    };
                    Segment::Run(run)
                }
            };
            self.segments.push(segment);
        }
        if self.active.is_some_and(|key| self.run(key).is_none()) {
            self.active = None;
        }
        if let Some(id) = &self.table_active
            && self.table(id).is_none()
        {
            self.table_active = None;
        }
        // The table asked for has landed: what was typed goes in its first cell.
        if self.queued.is_empty()
            && let Some(due) = self.table_due.take()
        {
            let new = self.segments.iter_mut().find_map(|s| match s {
                Segment::Table(t) if !due.known.contains(t.id()) => Some(t),
                _ => None,
            });
            if let Some(t) = new {
                if !due.first.text.is_empty() {
                    t.cells[0][0].insert(&due.first.text);
                    t.changed = Some(NOW);
                }
                t.focus = Some((0, 0));
                self.table_active = Some(t.id().to_string());
                self.focus_due = Some(format!("cell/{}/0/0", t.id()));
            }
        }
        for src in srcs {
            self.fetch(src);
        }
    }

    fn run(&self, key: usize) -> Option<&Run> {
        self.segments.iter().find_map(|s| match s {
            Segment::Run(run) if run.key == key => Some(run),
            _ => None,
        })
    }

    fn run_mut(&mut self, key: usize) -> Option<&mut Run> {
        self.segments.iter_mut().find_map(|s| match s {
            Segment::Run(run) if run.key == key => Some(run),
            _ => None,
        })
    }

    /// The editor a run's field binds to.
    pub fn run_edit(&mut self, key: usize) -> &mut TextEdit {
        match self.segments.iter_mut().find_map(|s| match s {
            Segment::Run(run) if run.key == key => Some(run),
            _ => None,
        }) {
            Some(run) => &mut run.edit,
            None => &mut self.scratch,
        }
    }

    /// The run the formatting bar acts on.
    pub fn active_run(&self) -> Option<&Run> {
        self.active.and_then(|key| self.run(key))
    }

    /// The block before segment `i`: the last block of a segment above it.
    fn anchor(&self, i: usize) -> Option<String> {
        self.segments[..i].iter().rev().find_map(|s| match s {
            Segment::Object(block) => Some(block.id.clone()),
            Segment::Table(t) => Some(t.id().to_string()),
            Segment::Run(run) => run.base.last().map(|b| b.id.clone()),
        })
    }

    /// A run changed: Markdown typed at a line's start becomes formatting,
    /// and the run saves once typing pauses.
    pub fn changed(&mut self, key: usize, clock: f64) {
        let travel = self.travel.take();
        if let Some(run) = self.run_mut(key) {
            rich::shortcuts(&mut run.edit);
            if run.rich {
                todo_shortcut(&mut run.edit);
            }
            run.settle(travel);
            run.changed = Some(clock);
        }
        self.menu_sel = 0;
    }

    /// The `/` menu or `[[` picker open in the active run: its key and query.
    pub fn menu(&self) -> Option<(usize, slash::Query)> {
        let key = self.active?;
        if !self.can_edit() {
            return None;
        }
        let query = slash::query(&self.run(key)?.edit)?;
        (self.menu_closed != Some((key, query.range.start))).then_some((key, query))
    }

    fn rich_page(&self) -> bool {
        matches!(&self.page, Some(Load::Ready(page)) if page.is_rich())
    }

    pub fn menu_items(&self, query: &slash::Query) -> Vec<&'static slash::Item> {
        slash::items(self.rich_page(), &query.text)
    }

    /// Pages in the Space shown to link to, but the page itself.
    pub fn menu_pages(&self, query: &slash::Query) -> Vec<&PageSummary> {
        let Some((space, page)) = &self.selected else {
            return vec![];
        };
        match self.pages.get(space) {
            Some(Load::Ready(pages)) => slash::pages(pages, &query.text, page),
            _ => vec![],
        }
    }

    /// A key in a run, before its editor: the menu's keys while it's open,
    /// Tab, Shift-Tab and Backspace on a to-do, Return in its notes, and ⌘S.
    pub fn run_key(&mut self, key: usize, ev: &KeyEvent, tx: &mut Tx) -> bool {
        if ev.is_command('s') {
            self.save_now();
            return true;
        }
        if let Some((run, query)) = self.menu()
            && run == key
        {
            let n = match query.trigger {
                Trigger::Blocks => self.menu_items(&query).len(),
                Trigger::Pages => self.menu_pages(&query).len(),
            };
            let sel = self.menu_sel.min(n.saturating_sub(1));
            match ev.key {
                Key::Down if n > 0 => self.menu_sel = (sel + 1) % n,
                Key::Up if n > 0 => self.menu_sel = (sel + n - 1) % n,
                Key::Enter | Key::Tab if n > 0 => self.menu_choose(sel, tx),
                Key::Escape => self.menu_closed = Some((key, query.range.start)),
                _ => return false,
            }
            return true;
        }
        self.travel = ev.is_command('z').then_some(match ev.mods.shift {
            true => Travel::Redo,
            false => Travel::Undo,
        });
        let plain = !ev.mods.cmd && !ev.mods.alt && !ev.mods.ctrl;
        if !plain || !self.can_edit() {
            return false;
        }
        let shift = ev.mods.shift;
        let Some(run) = self.run_mut(key).filter(|run| run.rich) else {
            return false;
        };
        let done = match ev.key {
            Key::Tab => outline::indent(&mut run.edit, if shift { -1 } else { 1 }),
            Key::Backspace => outline::backspace(&mut run.edit),
            Key::Enter if !shift => outline::return_in_notes(&mut run.edit),
            _ => false,
        };
        if done {
            run.settle(None);
            run.changed = Some(tx.clock());
        }
        done
    }

    /// Row `i` of the open menu: a block to make, or a page to link.
    pub fn menu_choose(&mut self, i: usize, tx: &mut Tx) {
        let Some((key, query)) = self.menu() else {
            return;
        };
        let picked = match query.trigger {
            Trigger::Blocks => self.menu_items(&query).get(i).map(|item| Err(item.action)),
            Trigger::Pages => self
                .menu_pages(&query)
                .get(i)
                .map(|p| Ok((p.id.clone(), p.title.clone()))),
        };
        let Some(picked) = picked else {
            return;
        };
        let Some(run) = self.run_mut(key) else {
            return;
        };
        let (rich, e) = (run.rich, &mut run.edit);
        let range = query.range.clone();
        let mut table = false;
        match picked {
            Ok((id, title)) if rich => e.replace_with_pill(range, format!("page:{id}"), &title),
            // A simple page links in Markdown: [title](notes:<id>).
            Ok((id, title)) => {
                e.set_selection(range.start, range.end);
                e.insert(&title);
                let mut marks = e.marks().to_vec();
                let end = range.start + title.len();
                marks.push(rune::MarkRange::new(
                    range.start..end,
                    rune::Mark::Link(format!("notes:{id}")),
                ));
                e.set_marks(marks);
                e.set_caret(end);
            }
            Err(action) => {
                e.set_selection(range.start, range.end);
                e.insert("");
                match action {
                    Action::Block(b) => {
                        if let Some((_, pill)) = doc::todo_line(e, e.focus) {
                            let caret = e.focus - pill.len();
                            e.set_selection(pill.start, pill.end);
                            e.insert("");
                            e.set_caret(caret);
                        }
                        e.set_block(b);
                    }
                    Action::Todo => make_todo(e, 0),
                    Action::Rule => e.insert_rule(),
                    Action::Image => pick_image(tx),
                    Action::Table => table = true,
                    Action::PageLink => e.insert("[["),
                }
            }
        }
        run.settle(None);
        run.changed = Some(tx.clock());
        self.menu_sel = 0;
        self.focus_due = Some(format!("run/{key}"));
        if table {
            self.add_table(key);
            // Now, not from `poll`: a key typed straight after would still
            // reach the run.
            tx.focus("table-due", false);
        }
    }

    /// `/table` in run `key`: the run saves now rather than once typing
    /// pauses, the table goes in after it, and meanwhile a stand-in shows
    /// under the run with its first cell taking what's typed.
    fn add_table(&mut self, key: usize) {
        let Some(after) = self
            .segments
            .iter()
            .position(|s| matches!(s, Segment::Run(r) if r.key == key))
        else {
            return;
        };
        if let Segment::Run(run) = &mut self.segments[after] {
            run.changed = Some(NOW);
            run.edit.focused = false;
        }
        let known = self
            .segments
            .iter()
            .filter_map(|s| match s {
                Segment::Table(t) => Some(t.id().to_string()),
                _ => None,
            })
            .collect();
        self.queued.push(Queued::Table);
        self.table_due = Some(TableDue {
            known,
            after,
            first: focused(""),
        });
        self.focus_due = Some("table-due".into());
    }

    /// A pill clicked in run `key`: a checkbox ticks, a page link opens.
    pub fn pill_pressed(&mut self, key: usize, id: &str, clock: f64) -> bool {
        if let Some(todo) = doc::todo_of(id) {
            if !self.can_edit() {
                return true;
            }
            let Some(run) = self.run_mut(key) else {
                return true;
            };
            let pills = outline::tick(&mut run.edit, id);
            run.changed = Some(clock);
            let under = pills.len() - usize::from(!pills.is_empty() && !todo.checked);
            self.undo = (under > 0).then(|| Undo {
                notice: format!(
                    "Ticked with {under} to-do{} under it",
                    if under == 1 { "" } else { "s" }
                ),
                action: UndoAction::Untick { run: key, pills },
                due: None,
                held: false,
            });
            return true;
        }
        match id.strip_prefix("page:") {
            Some(page) => self.open_page(page),
            None => false,
        }
    }

    /// Opens a page linked from the one shown, in the same Space, once what's
    /// unsaved has landed.
    fn open_page(&mut self, page: &str) -> bool {
        let Some((space, _)) = self.selected.clone() else {
            return false;
        };
        for segment in &mut self.segments {
            if let Segment::Run(run) = segment
                && run.changed.is_some()
            {
                run.changed = Some(NOW);
            }
        }
        self.open_due = Some((space, page.to_string()));
        true
    }

    /// A link clicked: a page opens here, and an address in the browser.
    pub fn open_link(&mut self, url: &str, tx: &mut Tx) {
        let url = outline::target(url);
        if let Some(page) = url.strip_prefix("notes:") {
            self.open_page(page);
        } else if let Err(e) = tx.open_url(url) {
            self.notice = Some(format!("Couldn't open {url}: {e}"));
        }
    }

    /// Return in a run's paragraph. Rune's rich fields submit there (a chat
    /// composer sends); a page starts a new paragraph, as Option-Return does.
    pub fn new_paragraph(&mut self, key: usize, clock: f64) {
        if let Some(run) = self.run_mut(key) {
            if run.rich && outline::return_on_todo(&mut run.edit) {
                run.settle(None);
                run.changed = Some(clock);
                return;
            }
            let alt = rune::Mods {
                alt: true,
                ..rune::Mods::default()
            };
            run.edit.key(
                &KeyEvent {
                    key: rune::Key::Enter,
                    mods: alt,
                },
                None,
            );
            run.changed = Some(clock);
        }
    }

    /// A run lost focus: save it now if it has changes.
    pub fn leave(&mut self, key: usize) {
        if let Some(run) = self.run_mut(key)
            && run.changed.is_some()
        {
            run.changed = Some(NOW);
        }
    }

    /// ⌘S: save everything now, then a version.
    pub fn save_now(&mut self) {
        self.finish_edit();
        for segment in &mut self.segments {
            match segment {
                Segment::Run(run) => run.changed = Some(NOW),
                Segment::Table(t) => t.changed = Some(NOW),
                Segment::Object(_) => {}
            }
        }
        self.version_due = true;
    }

    /// The first run due to save: its key, the block before it, its blocks
    /// as written, and the edits from what the server has. Runs without a
    /// difference are skipped.
    fn due_edits(&mut self, clock: f64) -> Option<(usize, Option<String>, Vec<String>, Vec<Edit>)> {
        while let Some(i) = self.segments.iter().position(
            |s| matches!(s, Segment::Run(r) if r.changed.is_some_and(|t| clock - t >= SAVE_AFTER)),
        ) {
            let anchor = self.anchor(i);
            let Segment::Run(run) = &mut self.segments[i] else {
                unreachable!("found a run")
            };
            run.changed = None;
            let written = run.written();
            let edits = if run.rich {
                doc::diff(&run.base, &written, anchor.as_deref())
            } else {
                rich::diff(&run.base, &written, anchor.as_deref())
            };
            if !edits.is_empty() {
                return Some((run.key, anchor, written, edits));
            }
        }
        None
    }

    /// Sends the next due save, or the version ⌘S asked for once nothing is
    /// left to save. One request at a time, so each builds on the last.
    fn save_due(&mut self, clock: f64) -> bool {
        let Some((space, page)) = self.selected.clone() else {
            return false;
        };
        if let Some((key, anchor, sent, edits)) = self.due_edits(clock) {
            // A run at the top whose first line is a heading names the page.
            let title = match (&anchor, self.run(key), &self.page) {
                (None, Some(run), Some(Load::Ready(shown))) => {
                    let line = run.edit.line_range(0);
                    let text = run.edit.text[line].trim().to_string();
                    (run.edit.blocks().first() == Some(&Block::Heading(1))
                        && !text.is_empty()
                        && text != shown.title)
                        .then_some(text)
                }
                _ => None,
            };
            let renamed = title.is_some();
            self.saving += 1;
            self.call(move |api| {
                let result = api.edit(&space, &page, &edits, title.as_deref());
                Msg::Saved {
                    space,
                    page,
                    run: Some(key),
                    anchor,
                    sent,
                    renamed,
                    result,
                }
            });
            return true;
        }
        if let Some((id, value, rev)) = self.due_table(clock) {
            self.send(vec![Edit::ReplaceBlock {
                block: id,
                value,
                rev,
            }]);
            return true;
        }
        let pending = self.pending();
        if !pending && !self.queued.is_empty() {
            let edits = match self.queued.remove(0) {
                // One request, so the blocks move together or not at all.
                Queued::Move { blocks, after } => {
                    let afters = std::iter::once(after).chain(blocks.iter().cloned().map(Some));
                    blocks
                        .iter()
                        .zip(afters)
                        .map(|(block, after)| Edit::Move {
                            block: block.clone(),
                            after,
                        })
                        .collect()
                }
                Queued::Table => vec![Edit::InsertBlocks {
                    id: None,
                    after: self.insert_after(),
                    values: vec![serde_json::json!({"type": "table", "rows": [
                        [{"text": ""}, {"text": ""}],
                        [{"text": ""}, {"text": ""}],
                    ]})],
                }],
            };
            self.send(edits);
            return true;
        }
        if !pending && let Some((to, force)) = self.convert_due.take() {
            self.saving += 1;
            self.call(move |api| {
                let result = api.convert(&space, &page, &to, force);
                Msg::Converted {
                    space,
                    page,
                    to,
                    result,
                }
            });
            return true;
        }
        if self.version_due && !pending {
            self.version_due = false;
            self.saving += 1;
            self.call(move |api| Msg::Version(api.save_version(&space)));
            return true;
        }
        false
    }

    /// After a run's save, its blocks on the server are the ones after its
    /// anchor: they become its base, with their IDs.
    fn rebase(&mut self, key: usize, anchor: Option<&str>, sent: &[String], page: &Page) {
        let start = match anchor {
            None => 0,
            Some(a) => match page.blocks.iter().position(|b| b.id == a) {
                Some(i) => i + 1,
                None => return,
            },
        };
        let Some(blocks) = page.blocks.get(start..start + sent.len()) else {
            return;
        };
        let base: Option<Vec<Base>> = blocks
            .iter()
            .zip(sent)
            .map(|(b, canon)| {
                if page.is_rich() {
                    let base = doc::base_of(b);
                    return (&base.canon == canon).then_some(base);
                }
                (rich::canonical(&b.text).as_ref() == Some(canon)).then(|| Base {
                    id: b.id.clone(),
                    text: b.text.clone(),
                    canon: canon.clone(),
                    rev: 0,
                })
            })
            .collect();
        if let (Some(base), Some(run)) = (base, self.run_mut(key)) {
            run.base = base;
        }
    }

    /// Converts the page shown to `simple` or `rich`, after saving what's
    /// unsaved. Converting to simple without `force` stops to say what it
    /// would lose.
    pub fn convert(&mut self, to: &str, force: bool) {
        if !self.can_edit() {
            return;
        }
        self.finish_edit();
        for segment in &mut self.segments {
            if let Segment::Run(run) = segment
                && run.changed.is_some()
            {
                run.changed = Some(NOW);
            }
        }
        self.convert_refused = None;
        self.convert_due = Some((to.to_string(), force));
    }

    /// Changes a rich object block to `value` (its content), or removes it
    /// with `None`.
    pub fn change_object(&mut self, id: &str, value: Option<serde_json::Value>) {
        let Some((space, page)) = self.selected.clone() else {
            return;
        };
        let Some(i) = self.segments.iter().position(|s| {
            matches!(s, Segment::Object(b) if b.id == id)
                || matches!(s, Segment::Table(t) if t.id() == id && value.is_none())
        }) else {
            return;
        };
        let rev = match &self.segments[i] {
            Segment::Object(b) => b.rev(),
            Segment::Table(t) => t.block.rev(),
            Segment::Run(_) => unreachable!("found an object"),
        };
        let edit = match value {
            Some(value) => {
                let Segment::Object(block) = &mut self.segments[i] else {
                    unreachable!("found an object")
                };
                // Show the change at once; the server's answer replaces it.
                if let Some(map) = value.as_object() {
                    let rest = map.clone().into_iter().filter(|(k, _)| k != "text");
                    block.rest = rest.chain([("rev".into(), rev.into())]).collect();
                }
                Edit::ReplaceBlock {
                    block: id.to_string(),
                    value,
                    rev,
                }
            }
            None => {
                self.segments.remove(i);
                Edit::DeleteBlock {
                    block: id.to_string(),
                    rev,
                }
            }
        };
        self.saving += 1;
        self.call(move |api| {
            let result = api.edit(&space, &page, &[edit], None);
            Msg::Saved {
                space,
                page,
                run: None,
                anchor: None,
                sent: vec![],
                renamed: false,
                result,
            }
        });
    }

    /// Renames the page shown to the title typed, if it changed.
    pub fn rename(&mut self) {
        let title = self.title.text.trim().to_string();
        let (Some((space, page)), Some(Load::Ready(shown))) = (self.selected.clone(), &self.page)
        else {
            return;
        };
        if !self.can_edit() || title.is_empty() || title == shown.title {
            return;
        }
        self.saving += 1;
        self.call(move |api| {
            let result = api.edit(&space, &page, &[], Some(&title));
            Msg::Saved {
                space,
                page,
                run: None,
                anchor: None,
                sent: vec![],
                renamed: true,
                result,
            }
        });
    }

    /// Whether a run or table has changes still to send.
    fn pending(&self) -> bool {
        self.segments.iter().any(|s| match s {
            Segment::Run(r) => r.changed.is_some(),
            Segment::Table(t) => t.changed.is_some(),
            Segment::Object(_) => false,
        })
    }

    /// Sends block edits for the page shown; the answer lands in `Saved`.
    fn send(&mut self, edits: Vec<Edit>) {
        let Some((space, page)) = self.selected.clone() else {
            return;
        };
        self.saving += 1;
        self.call(move |api| {
            let result = api.edit(&space, &page, &edits, None);
            Msg::Saved {
                space,
                page,
                run: None,
                anchor: None,
                sent: vec![],
                renamed: false,
                result,
            }
        });
    }

    fn table(&self, id: &str) -> Option<&Table> {
        self.segments.iter().find_map(|s| match s {
            Segment::Table(t) if t.id() == id => Some(t),
            _ => None,
        })
    }

    fn table_mut(&mut self, id: &str) -> Option<&mut Table> {
        self.segments.iter_mut().find_map(|s| match s {
            Segment::Table(t) if t.id() == id => Some(t),
            _ => None,
        })
    }

    /// The editor a table cell's field binds to.
    pub fn cell_edit(&mut self, id: &str, row: usize, col: usize) -> &mut TextEdit {
        let found = self.segments.iter_mut().find_map(|s| match s {
            Segment::Table(t) if t.id() == id => t.cells.get_mut(row)?.get_mut(col),
            _ => None,
        });
        match found {
            Some(edit) => edit,
            None => &mut self.scratch,
        }
    }

    /// A cell changed: the table saves once typing pauses.
    pub fn table_changed(&mut self, id: &str, clock: f64) {
        if let Some(t) = self.table_mut(id) {
            t.cells
                .iter_mut()
                .flatten()
                .for_each(outline::link_addresses);
            t.changed = Some(clock);
        }
    }

    /// A drag on the border after column `col`. Up saves; a cancelled drag
    /// puts the widths back.
    pub fn table_resize(&mut self, id: &str, col: usize, d: &rune::Drag, clock: f64) {
        let Some(t) = self.table_mut(id) else {
            return;
        };
        let px = t.px.max(1.0);
        match d.phase {
            rune::Phase::Down => {
                t.resizing = Some((0..t.width()).map(|c| t.col_width(c)).collect());
            }
            rune::Phase::Move => t.resize(col, d.dx / px, 48.0 / px),
            rune::Phase::Up => {
                if d.cancelled() {
                    t.resize(col, 0.0, 0.0);
                } else {
                    t.changed = Some(clock);
                }
                t.resizing = None;
            }
        }
    }

    /// A double click on a column border: every column as wide.
    pub fn table_equal_widths(&mut self, id: &str, clock: f64) {
        if let Some(t) = self.table_mut(id) {
            t.equal_widths();
            t.changed = Some(clock);
        }
    }

    pub fn table_focus(&mut self, id: &str, row: usize, col: usize) {
        if let Some(t) = self.table_mut(id) {
            t.focus = Some((row, col));
            self.table_active = Some(id.to_string());
        }
    }

    /// Enter in a cell: the cell below, after a new row at the bottom.
    pub fn cell_submit(&mut self, id: &str, row: usize, col: usize) {
        let Some(t) = self.table_mut(id) else {
            return;
        };
        if row + 1 >= t.cells.len() {
            t.insert_row(row + 1);
            t.changed = Some(NOW);
        }
        self.focus_due = Some(format!("cell/{id}/{}/{col}", row + 1));
    }

    /// A table control: adds or removes the focused cell's row or column,
    /// saving at once, or removes the table.
    pub fn table_op(&mut self, id: &str, op: TableOp) {
        if op == TableOp::Remove {
            self.table_active = None;
            return self.change_object(id, None);
        }
        let Some(t) = self.table_mut(id) else {
            return;
        };
        let (row, col) = t.focus.unwrap_or((t.cells.len() - 1, t.width() - 1));
        let focus = match op {
            TableOp::RowAbove => {
                t.insert_row(row);
                (row, col)
            }
            TableOp::RowBelow => {
                t.insert_row(row + 1);
                (row + 1, col)
            }
            TableOp::ColLeft => {
                t.insert_col(col);
                (row, col)
            }
            TableOp::ColRight => {
                t.insert_col(col + 1);
                (row, col + 1)
            }
            TableOp::RemoveRow => {
                t.remove_row(row);
                (row.min(t.cells.len() - 1), col)
            }
            TableOp::RemoveCol => {
                t.remove_col(col);
                (row, col.min(t.width() - 1))
            }
            TableOp::Align(a) => {
                let next = (t.align(col) != Some(a)).then_some(a);
                t.set_align(col, next);
                (row, col)
            }
            TableOp::Remove => unreachable!("handled above"),
        };
        t.focus = Some(focus);
        t.changed = Some(NOW);
        self.focus_due = Some(format!("cell/{id}/{}/{}", focus.0, focus.1));
    }

    /// The first table due to save: its ID, content and the rev it's based
    /// on. Tables that hold what the server has are skipped.
    fn due_table(&mut self, clock: f64) -> Option<(String, serde_json::Value, u64)> {
        for segment in &mut self.segments {
            if let Segment::Table(t) = segment
                && t.changed.is_some_and(|c| clock - c >= SAVE_AFTER)
            {
                t.changed = None;
                if !t.same_as(&t.block) {
                    return Some((t.id().to_string(), t.content(), t.block.rev()));
                }
            }
        }
        None
    }

    /// The blocks a grip beside run `key`'s caret drags: the caret's block,
    /// or every block a selection touches, in page order. Only once
    /// everything in the run is saved, so they're the server's blocks.
    pub fn grip_blocks(&self, key: usize) -> Vec<&Base> {
        let Some(run) = self.run(key) else {
            return Vec::new();
        };
        let written = run.written();
        let saved = run.changed.is_none()
            && written.len() == run.base.len()
            && written.iter().zip(&run.base).all(|(w, b)| *w == b.canon);
        if !saved {
            return Vec::new();
        }
        let groups = run.block_lines();
        let group_of = |byte: usize| {
            let line = run.edit.line_of_byte(byte);
            groups.iter().rposition(|lines| lines.start <= line)
        };
        let (Some(a), Some(b)) = (group_of(run.edit.anchor), group_of(run.edit.focus)) else {
            return Vec::new();
        };
        let (from, mut to) = (a.min(b), a.max(b));
        // What's under a to-do moves with it.
        let level = |i: usize| doc::level_of(&run.base.get(i)?.canon);
        if let Some(own) = level(from).filter(|_| run.rich) {
            while level(to + 1).is_some_and(|l| l > own) {
                to += 1;
            }
        }
        run.base
            .get(from..=to.min(run.base.len().saturating_sub(1)))
            .map(|bases| bases.iter().collect())
            .unwrap_or_default()
    }

    /// `blocks` (in page order) were dropped on segment `i`: below it or
    /// above it, or in a run, after the block at byte `offset` (above the
    /// run at its top). The move waits for unsaved edits, then goes to the
    /// server.
    pub fn dropped(&mut self, blocks: &[String], i: usize, below: bool, offset: Option<usize>) {
        let Some(block) = blocks.first() else {
            return;
        };
        self.drop_hint = None;
        if !self.can_edit() || i >= self.segments.len() {
            return;
        }
        let after = match (&self.segments[i], offset) {
            (Segment::Run(run), Some(byte)) if below => {
                let line = run.edit.line_of_byte(byte);
                run.block_lines()
                    .iter()
                    .rposition(|lines| lines.start <= line)
                    .and_then(|g| run.base.get(g).or(run.base.last()))
                    .map(|b| b.id.clone())
                    .or_else(|| self.anchor(i))
            }
            (Segment::Run(run), None) if below => run
                .base
                .last()
                .map(|b| b.id.clone())
                .or_else(|| self.anchor(i)),
            (segment, _) if below => segment.first_id().map(String::from),
            _ => self.anchor(i),
        };
        // Dropped on itself (or among the blocks dragged), or where it
        // already is.
        let at = self
            .segments
            .iter()
            .position(|s| s.first_id() == Some(block));
        if after.as_ref().is_some_and(|a| blocks.contains(a))
            || at.is_some_and(|at| self.anchor(at) == after)
        {
            return;
        }
        for segment in &mut self.segments {
            if let Segment::Run(run) = segment
                && run.changed.is_some()
            {
                run.changed = Some(NOW);
            }
        }
        self.queued.push(Queued::Move {
            blocks: blocks.to_vec(),
            after,
        });
    }

    /// Starts editing an object's source, saving any open already.
    pub fn start_edit(&mut self, block: &str) {
        self.finish_edit();
        let Some(text) = self.segments.iter().find_map(|s| match s {
            Segment::Object(b) if b.id == block => Some(object_source(b)),
            _ => None,
        }) else {
            return;
        };
        self.editing = Some(Editing {
            id: block.to_string(),
            original: text.clone(),
            edit: focused(&text),
        });
    }

    pub fn cancel_edit(&mut self) {
        self.editing = None;
    }

    /// Finishes the source editor for this block, if it's still the one
    /// open: a blur can arrive after a click has opened another.
    pub fn finish_if(&mut self, id: &str) {
        if self.editing.as_ref().is_some_and(|e| e.id == id) {
            self.finish_edit();
        }
    }

    /// Closes the source editor and sends its change, if any.
    pub fn finish_edit(&mut self) {
        let Some(editing) = self.editing.take() else {
            return;
        };
        let Some((space, page)) = self.selected.clone() else {
            return;
        };
        let text = editing.edit.text.clone();
        if text == editing.original {
            return;
        }
        // Show the new text at once; the server's answer replaces it.
        if let Some(Segment::Object(b)) = self
            .segments
            .iter_mut()
            .find(|s| matches!(s, Segment::Object(b) if b.id == editing.id))
        {
            b.text = text.clone();
        }
        let edit = Edit::Replace {
            block: editing.id,
            text: text.clone(),
            expect: editing.original,
        };
        self.saving += 1;
        self.call(move |api| {
            let result = api.edit(&space, &page, &[edit], None);
            Msg::Saved {
                space,
                page,
                run: None,
                anchor: None,
                sent: vec![text],
                renamed: false,
                result,
            }
        });
    }

    /// Applies a formatting change to the active run and gives it focus back.
    pub fn format(&mut self, tx: &mut Tx, change: &dyn Fn(&mut TextEdit)) {
        let Some(key) = self.active else {
            return;
        };
        if let Some(run) = self.run_mut(key) {
            change(&mut run.edit);
            run.settle(None);
            run.changed = Some(tx.clock());
        }
        tx.focus(format!("run/{key}"), false);
    }

    /// Opens the link field, or removes the link at the caret.
    pub fn toggle_link(&mut self, tx: &mut Tx) {
        let Some(run) = self.active_run() else {
            return;
        };
        if run.edit.active_link().and_then(outline::own_link).is_some() {
            self.format(tx, &|e| e.set_link(None));
            return;
        }
        self.link = Some(focused(""));
        tx.focus("link-url", false);
    }

    /// The pages that what's typed in the link field could name.
    pub fn link_pages(&self) -> Vec<&PageSummary> {
        let typed = self.link.as_ref().map_or("", |e| e.text.trim());
        let (Some((space, page)), None) = (&self.selected, outline::address_of(typed)) else {
            return vec![];
        };
        match self.pages.get(space) {
            Some(Load::Ready(pages)) if !typed.is_empty() => slash::pages(pages, typed, page),
            _ => vec![],
        }
    }

    /// Links the active run's selection to the address typed, or else to the
    /// first page it names. Neither leaves the field open.
    pub fn apply_link(&mut self, tx: &mut Tx) {
        let typed = self.link.as_ref().map_or("", |e| e.text.trim());
        let page = self.link_pages().first().map(|p| format!("notes:{}", p.id));
        match outline::address_of(typed).or(page) {
            Some(url) => self.link_to(&url, tx),
            None if typed.is_empty() => {
                self.link = None;
                if let Some(key) = self.active {
                    tx.focus(format!("run/{key}"), false);
                }
            }
            None => {}
        }
    }

    /// Links the active run's selection.
    pub fn link_to(&mut self, url: &str, tx: &mut Tx) {
        self.link = None;
        self.format(tx, &|e| e.set_link(Some(url)));
    }

    /// The block an image goes after: the one at the active run's caret,
    /// else the page's last.
    fn insert_after(&self) -> Option<String> {
        let at = self.active.and_then(|key| {
            self.segments
                .iter()
                .position(|s| matches!(s, Segment::Run(r) if r.key == key))
        });
        let Some(i) = at else {
            return match &self.page {
                Some(Load::Ready(page)) => page.blocks.last().map(|b| b.id.clone()),
                _ => None,
            };
        };
        let Segment::Run(run) = &self.segments[i] else {
            unreachable!("found a run")
        };
        let line = run.edit.line_of_byte(run.edit.range().1);
        match run
            .block_lines()
            .iter()
            .rposition(|lines| lines.start <= line)
        {
            Some(g) => run
                .base
                .get(g)
                .or(run.base.last())
                .map(|b| b.id.clone())
                .or_else(|| self.anchor(i)),
            None => self.anchor(i),
        }
    }

    /// Uploads images to the page's Space and inserts them, in order, after
    /// the block at the caret.
    pub fn upload(&mut self, sources: Vec<Source>) {
        let Some((space, page)) = self.selected.clone() else {
            return;
        };
        if !self.can_edit() || sources.is_empty() {
            return;
        }
        let names: Vec<String> = sources
            .iter()
            .map(|s| match s {
                Source::File(path) => path
                    .file_name()
                    .map_or("image".into(), |n| n.to_string_lossy().into_owned()),
                Source::Png(_) => "Pasted image.png".into(),
            })
            .collect();
        let after = self.insert_after();
        self.uploads.extend(names.iter().cloned());
        let named: Vec<(String, Source)> = names.iter().cloned().zip(sources).collect();
        self.call(move |api| {
            let mut lines = Vec::new();
            let mut failed = None;
            for (name, source) in named {
                let read = match source {
                    Source::File(path) => match image_type(&path) {
                        None => Err(format!("{name} isn't an image Guillam can show.")),
                        Some(kind) => std::fs::read(&path)
                            .map(|bytes| (kind, bytes))
                            .map_err(|e| format!("Couldn't read {name}: {e}")),
                    },
                    Source::Png(bytes) => Ok(("image/png", bytes)),
                };
                let uploaded = read.and_then(|(kind, bytes)| {
                    api.upload(&space, &page, &name, kind, bytes)
                        .map_err(|e| format!("Couldn't upload {name}: {e}"))
                });
                match uploaded {
                    Ok(id) => lines.push(format!("![{}](att:{id})", alt_text(&name))),
                    Err(e) => failed = Some(e),
                }
            }
            let result = if lines.is_empty() {
                Err(api::Error::Other(failed.clone().unwrap_or_default()))
            } else {
                let insert = Edit::Insert {
                    id: None,
                    after,
                    text: lines.join("\n\n"),
                };
                api.edit(&space, &page, &[insert], None)
            };
            Msg::Uploaded {
                space,
                page,
                names,
                failed,
                result,
            }
        });
    }

    /// A paste into a run: image files or a picture upload; anything else
    /// pastes as text.
    /// Text pasted in run `key`: an address over selected words links them,
    /// and lines pasted in a to-do's notes stay in them.
    pub fn paste_text(&mut self, key: usize, text: &str, clock: f64) -> bool {
        let Some(run) = self.run_mut(key) else {
            return false;
        };
        let done = outline::paste_link(&mut run.edit, text)
            || (run.rich
                && text.trim_end().contains('\n')
                && outline::paste_in_notes(&mut run.edit, text));
        if done {
            run.settle(None);
            run.changed = Some(clock);
        }
        done
    }

    pub fn paste(&mut self, content: &ClipboardContent) -> bool {
        let files: Vec<PathBuf> = content
            .files()
            .iter()
            .filter(|p| image_type(p).is_some())
            .cloned()
            .collect();
        if !files.is_empty() {
            self.upload(files.into_iter().map(Source::File).collect());
            return true;
        }
        if content.text().trim().is_empty()
            && let Some(image) = content.image()
        {
            self.upload(vec![Source::Png(image.png().to_vec())]);
            return true;
        }
        false
    }

    /// Downloads an attachment the page shows, once.
    fn fetch(&mut self, src: String) {
        let (Some(id), Some((space, _))) = (src.strip_prefix("att:"), &self.selected) else {
            return;
        };
        if self.api.is_none()
            || self.images.contains_key(&src)
            || !self.requested.insert(src.clone())
        {
            return;
        }
        let (id, space) = (id.to_string(), space.clone());
        self.call(move |api| {
            let result = api.attachment(&space, &id);
            Msg::Attachment(src, result)
        });
    }

    /// Creates an untitled page in the Space shown (or the first one the
    /// caller can edit) and opens it.
    pub fn new_page(&mut self) {
        let space = match &self.selected {
            Some((space, _)) if self.can_edit_in(space) => space.clone(),
            _ => match &self.spaces {
                Load::Ready(spaces) => match spaces.iter().find(|s| s.role != "viewer") {
                    Some(s) => s.id.clone(),
                    None => return,
                },
                _ => return,
            },
        };
        if self.creating {
            return;
        }
        self.creating = true;
        self.finish_edit();
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let path = format!("untitled-{secs}");
        self.call(move |api| {
            let result = api.create_page(&space, &path, "Untitled");
            Msg::Created(space, result)
        });
    }

    /// Starts naming a new page in the sidebar: at the top of `space`, or
    /// under the page at path `parent`.
    pub fn start_naming(&mut self, space: &str, parent: Option<String>) {
        if !self.can_edit_in(space) {
            return;
        }
        // A topic is named on its Space's home when that's open.
        if parent.is_none() && self.home.as_ref().is_some_and(|h| h.space == space) {
            self.reveal_page();
        }
        self.collapsed.remove(space);
        self.naming = Some(Naming {
            space: space.to_string(),
            parent,
            edit: focused(""),
        });
    }

    pub fn naming_edit(&mut self) -> &mut TextEdit {
        &mut self
            .naming
            .get_or_insert_with(|| Naming {
                space: String::new(),
                parent: None,
                edit: TextEdit::default(),
            })
            .edit
    }

    /// The path a page being named gets: its name as a slug, under its
    /// parent, unlike any page in the Space.
    pub fn naming_path(&self, naming: &Naming) -> String {
        let taken: HashSet<&str> = match self.pages.get(&naming.space) {
            Some(Load::Ready(pages)) => pages.iter().map(|p| p.path.as_str()).collect(),
            _ => HashSet::new(),
        };
        slug(naming.edit.text.trim(), &taken, naming.parent.as_deref())
    }

    pub fn cancel_naming(&mut self) {
        self.naming = None;
    }

    /// Return in the name field: creates the page, its path made from the
    /// name, and opens it. An empty name cancels.
    pub fn finish_naming(&mut self) {
        let Some(naming) = self.naming.take() else {
            return;
        };
        let name = naming.edit.text.trim().to_string();
        if name.is_empty() || self.creating {
            return;
        }
        let path = self.naming_path(&naming);
        self.creating = true;
        self.finish_edit();
        let space = naming.space;
        self.call(move |api| {
            let result = api.create_page(&space, &path, &name);
            Msg::Created(space, result)
        });
    }

    /// The path `drag` gets dropped on the page `target` in `space` (`None`:
    /// the top), or `None` when it can't go there: another Space, itself or
    /// a page under it, where it is already, or deeper than paths go.
    pub fn page_move_path(
        &self,
        drag: &PageDrag,
        space: &str,
        target: Option<&str>,
    ) -> Option<String> {
        if drag.space != space || !self.can_edit_in(space) {
            return None;
        }
        let Some(Load::Ready(pages)) = self.pages.get(space) else {
            return None;
        };
        let parent = match target {
            Some(id) => Some(pages.iter().find(|p| p.id == id)?.path.as_str()),
            None => None,
        };
        let inside = format!("{}/", drag.path);
        let under = |path: &str| path == drag.path || path.starts_with(&inside);
        if parent.is_some_and(under) || parent == drag.path.rsplit_once('/').map(|(p, _)| p) {
            return None;
        }
        // Paths go 8 deep, and the pages under it keep their depth below it.
        let depth = |path: &str| path.split('/').count();
        let below = pages
            .iter()
            .filter(|p| under(&p.path))
            .map(|p| depth(&p.path) - depth(&drag.path))
            .max()
            .unwrap_or(0);
        if parent.map_or(0, depth) + 1 + below > 8 {
            return None;
        }
        let taken: HashSet<&str> = pages
            .iter()
            .map(|p| p.path.as_str())
            .filter(|p| !under(p))
            .collect();
        let name = drag.path.rsplit('/').next().unwrap_or(&drag.path);
        Some(slug(name, &taken, parent))
    }

    /// Moves a dragged page inside `target` (`None`: to the top of `space`).
    pub fn move_page(&mut self, drag: &PageDrag, space: &str, target: Option<&str>) {
        self.page_drop = None;
        let Some(path) = self.page_move_path(drag, space, target) else {
            return;
        };
        let Some(Load::Ready(pages)) = self.pages.get(space) else {
            return;
        };
        let title_of = |id: &str| pages.iter().find(|p| p.id == id).map(|p| p.title.clone());
        let title = title_of(&drag.id).unwrap_or_default();
        let notice = match target.and_then(title_of) {
            Some(into) => format!("Moved “{title}” to {into}"),
            None => format!("Moved “{title}” to the top of {}", self.space_name(space)),
        };
        let (space, page, from) = (space.to_string(), drag.id.clone(), drag.path.clone());
        self.call(move |api| {
            let result = api.move_page(&space, &page, &path, None);
            Msg::Moved {
                space,
                from,
                notice: Some(notice),
                result,
            }
        });
    }

    /// Pressing a Space's header: opens its home and shows its pages, or,
    /// when its home is shown already, folds its pages away or back.
    pub fn press_space(&mut self, space: &str) {
        if self.home.as_ref().is_some_and(|h| h.space == space) {
            if self.desk.both || self.desk.front == Front::Page {
                self.toggle_space(space);
            }
            self.reveal_page();
            return;
        }
        self.reveal_page();
        self.collapsed.remove(space);
        self.open_home(space);
    }

    /// Shows a Space's home, and loads what it needs.
    pub fn open_home(&mut self, space: &str) {
        self.open_due = None;
        self.arrive(Place::Home(space.to_string()));
        self.finish_edit();
        self.notice = None;
        self.selected = None;
        self.page = None;
        self.segments.clear();
        self.active = None;
        self.home = Some(Home {
            space: space.to_string(),
            ..Home::default()
        });
        self.load_home();
    }

    fn load_home(&mut self) {
        let Some(home) = &self.home else {
            return;
        };
        let space = home.space.clone();
        self.load_pages(space.clone());
        self.call(move |api| {
            let result = api
                .archived_pages(&space)
                .and_then(|archived| Ok((archived, api.todos()?)));
            Msg::Home(space, result)
        });
    }

    /// The Space's topics (top-level pages), the To-dos inbox first and the
    /// rest by title, each with the pages under it in tree order.
    pub fn topics(&self, space: &str) -> Vec<(&PageSummary, Vec<&PageSummary>)> {
        let Some(Load::Ready(pages)) = self.pages.get(space) else {
            return Vec::new();
        };
        let mut topics: Vec<_> = pages
            .iter()
            .filter(|p| !p.path.contains('/'))
            .map(|t| {
                let inside = format!("{}/", t.path);
                let mut under: Vec<_> = pages
                    .iter()
                    .filter(|p| p.path.starts_with(&inside))
                    .collect();
                under.sort_by(|a, b| a.path.split('/').cmp(b.path.split('/')));
                (t, under)
            })
            .collect();
        topics.sort_by_key(|(t, _)| (t.path != INBOX, t.title.to_lowercase()));
        topics
    }

    pub fn topic_menu(&mut self, id: Option<String>) {
        if let Some(home) = &mut self.home {
            home.menu = id;
        }
    }

    pub fn toggle_topic(&mut self, id: &str) {
        if let Some(home) = &mut self.home
            && !home.open.remove(id)
        {
            home.open.insert(id.to_string());
        }
    }

    pub fn start_renaming(&mut self, id: &str) {
        let title = self.topic(id).map(|t| t.title.clone()).unwrap_or_default();
        if let Some(home) = &mut self.home {
            home.menu = None;
            let mut edit = focused(&title);
            edit.set_selection(0, title.len());
            home.renaming = Some((id.to_string(), edit));
        }
    }

    pub fn renaming_edit(&mut self) -> &mut TextEdit {
        match self.home.as_mut().and_then(|h| h.renaming.as_mut()) {
            Some((_, edit)) => edit,
            None => &mut self.scratch,
        }
    }

    pub fn cancel_renaming(&mut self) {
        if let Some(home) = &mut self.home {
            home.renaming = None;
        }
    }

    fn topic(&self, id: &str) -> Option<&PageSummary> {
        let space = &self.home.as_ref()?.space;
        match self.pages.get(space) {
            Some(Load::Ready(pages)) => pages.iter().find(|p| p.id == id),
            _ => None,
        }
    }

    /// The path a topic renamed to `name` gets: the name as a slug, unlike
    /// any page outside the topic.
    pub fn rename_path(&self, id: &str, name: &str) -> Option<String> {
        let space = &self.home.as_ref()?.space;
        let topic = self.topic(id)?;
        let Some(Load::Ready(pages)) = self.pages.get(space) else {
            return None;
        };
        let inside = format!("{}/", topic.path);
        let taken: HashSet<&str> = pages
            .iter()
            .map(|p| p.path.as_str())
            .filter(|p| *p != topic.path && !p.starts_with(&inside))
            .collect();
        Some(slug(name, &taken, None))
    }

    /// Return in a topic's name field: renames it, and moves it with its
    /// pages to a path made from the new name.
    pub fn finish_renaming(&mut self) {
        let Some((space, (id, edit))) = self
            .home
            .as_mut()
            .and_then(|h| Some((h.space.clone(), h.renaming.take()?)))
        else {
            return;
        };
        let name = edit.text.trim().to_string();
        let (Some(topic), Some(path)) = (self.topic(&id), self.rename_path(&id, &name)) else {
            return;
        };
        if name.is_empty() || name == topic.title {
            return;
        }
        self.call(move |api| {
            let result = api.move_page(&space, &id, &path, Some(&name));
            Msg::TopicChanged(space, result)
        });
    }

    /// Archives a topic with its pages at once, then offers Undo. The notice
    /// says what went with it: its pages, and its open to-dos as the server
    /// counts them just before.
    pub fn archive_topic(&mut self, space: &str, id: &str) {
        if let Some(home) = &mut self.home {
            home.menu = None;
        }
        let Some(Load::Ready(pages)) = self.pages.get(space) else {
            return;
        };
        let Some(topic) = pages.iter().find(|p| p.id == id) else {
            return;
        };
        let inside = format!("{}/", topic.path);
        let under = pages.iter().filter(|p| p.path.starts_with(&inside)).count();
        let (space, id, path) = (space.to_string(), id.to_string(), topic.path.clone());
        let title = topic.title.clone();
        self.call(move |api| {
            let todos = api.todos().map_or(0, |groups| {
                groups
                    .iter()
                    .filter(|g| g.space.id == space)
                    .flat_map(|g| &g.pages)
                    .filter(|p| p.path == path || p.path.starts_with(&inside))
                    .flat_map(|p| &p.todos)
                    .filter(|t| !t.checked)
                    .count()
            });
            let result = api.archive(&space, &id, true);
            Msg::Archived {
                notice: archived_notice(&title, under, todos),
                space,
                id,
                result,
            }
        });
    }

    /// Restores an archived topic with the pages archived with it.
    pub fn restore_topic(&mut self, space: &str, id: &str) {
        let (space, id) = (space.to_string(), id.to_string());
        self.call(move |api| {
            let result = api.archive(&space, &id, false);
            Msg::TopicChanged(space, result)
        });
    }

    /// Takes back what the Undo notice showing did.
    pub fn undo(&mut self) {
        let Some(undo) = self.undo.take() else {
            return;
        };
        match undo.action {
            UndoAction::Untick { run, pills } => {
                if let Some(run) = self.run_mut(run) {
                    outline::untick(&mut run.edit, &pills);
                    run.changed = Some(NOW);
                }
            }
            UndoAction::Restore { space, id } => self.restore_topic(&space, &id),
            UndoAction::MoveBack { space, id, path } => {
                let from = self.page_path(&space, &id).unwrap_or_default();
                self.call(move |api| {
                    let result = api.move_page(&space, &id, &path, None);
                    Msg::Moved {
                        space,
                        from,
                        notice: None,
                        result,
                    }
                });
            }
        }
    }

    pub fn hold_undo(&mut self, held: bool) {
        if let Some(undo) = &mut self.undo {
            undo.held = held;
            // Leaving it gives the full time again.
            if !held {
                undo.due = None;
            }
        }
    }

    fn page_path(&self, space: &str, id: &str) -> Option<String> {
        match self.pages.get(space) {
            Some(Load::Ready(pages)) => pages.iter().find(|p| p.id == id).map(|p| p.path.clone()),
            _ => None,
        }
    }

    /// Where the window is: the page or Space home shown.
    pub fn here(&self) -> Option<Place> {
        match (&self.selected, &self.home) {
            (Some((space, page)), _) => Some(Place::Page(space.clone(), page.clone())),
            (None, Some(home)) => Some(Place::Home(home.space.clone())),
            _ => None,
        }
    }

    /// Before showing `to`: remembers where the window was, so Back returns
    /// there, and keeps `to` for the next launch.
    fn arrive(&mut self, to: Place) {
        self.reopen = None;
        let here = self.here();
        if !self.traveling
            && let Some(here) = here
            && here != to
        {
            self.back.retain(|p| *p != here);
            self.back.push(here);
            if self.back.len() > 50 {
                self.back.remove(0);
            }
            self.ahead.clear();
        }
        if let Some(path) = &self.place_file
            && let Ok(json) = serde_json::to_vec(&to)
        {
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir).ok();
            }
            std::fs::write(path, json).ok();
        }
    }

    /// Shows a place, as a click in the sidebar would.
    pub fn go(&mut self, place: Place) {
        self.reveal_page();
        match place {
            Place::Page(space, page) => self.select(space, page),
            Place::Home(space) => {
                self.collapsed.remove(&space);
                self.open_home(&space);
            }
        }
    }

    pub fn go_back(&mut self) {
        let Some(to) = self.back.pop() else {
            return;
        };
        if let Some(here) = self.here() {
            self.ahead.push(here);
        }
        self.traveling = true;
        self.go(to);
        self.traveling = false;
    }

    pub fn go_forward(&mut self) {
        let Some(to) = self.ahead.pop() else {
            return;
        };
        if let Some(here) = self.here() {
            self.back.push(here);
        }
        self.traveling = true;
        self.go(to);
        self.traveling = false;
    }

    /// Opens quick capture, filing to the topic shown (the top-level page
    /// above the page shown), or to the To-dos page.
    pub fn open_capture(&mut self) {
        let topic = self.selected.as_ref().and_then(|(space, _)| {
            let Some(Load::Ready(page)) = &self.page else {
                return None;
            };
            let top = page.path.split('/').next()?;
            let Some(Load::Ready(pages)) = self.pages.get(space) else {
                return None;
            };
            let t = pages.iter().find(|p| p.path == top)?;
            (self.can_edit_in(space) && t.path != INBOX)
                .then(|| (space.clone(), t.id.clone(), t.title.clone()))
        });
        self.palette = None;
        self.capture = Some(Capture {
            edit: focused(""),
            topic,
            added: Vec::new(),
            error: None,
        });
        self.focus_due = Some("capture-text".into());
    }

    pub fn close_capture(&mut self) {
        self.capture = None;
    }

    pub fn capture_edit(&mut self) -> &mut TextEdit {
        match &mut self.capture {
            Some(c) => &mut c.edit,
            None => &mut self.scratch,
        }
    }

    /// Return in quick capture: adds the to-do and leaves the field ready
    /// for the next one.
    pub fn capture_submit(&mut self) {
        let Some(capture) = &mut self.capture else {
            return;
        };
        let text = capture
            .edit
            .text
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if text.is_empty() {
            return;
        }
        capture.edit = focused("");
        capture.error = None;
        capture.added.push(text.clone());
        let topic = capture.topic.clone();
        self.call(move |api| {
            let page = topic.as_ref().map(|(s, p, _)| (s.as_str(), p.as_str()));
            let result = api.add_todo(&api::NewTodo {
                id: &api::todo_id(),
                text: &text,
                space: page.map(|(space, _)| space),
                page: page.map(|(_, page)| page),
                ..Default::default()
            });
            Msg::TodoAdded(text, result)
        });
    }

    pub fn toggle_archived(&mut self) {
        if let Some(home) = &mut self.home {
            home.show_archived = !home.show_archived;
        }
    }

    pub fn toggle_space(&mut self, space: &str) {
        if !self.collapsed.remove(space) {
            self.collapsed.insert(space.to_string());
        }
    }

    fn signed_in(&mut self, api: Arc<Api>) {
        self.server = TextEdit::new(api.server.clone());
        self.api = Some(api);
        self.phase = Phase::SignedIn;
        self.reload();
        self.refresh_guillam();
    }

    /// A call failed: a lost session signs out, anything else shows where it happened.
    fn failed(&mut self, error: api::Error) -> Option<String> {
        if error == api::Error::SignedOut {
            self.sign_out(Some(error.to_string()));
            return None;
        }
        Some(error.to_string())
    }

    fn shown(&self, space: &str, page: &str) -> bool {
        self.selected
            .as_ref()
            .is_some_and(|(s, p)| s == space && p == page)
    }

    fn receive(&mut self, msg: Msg) {
        match msg {
            Msg::Guillam(serial, result) => self.guillam_reply(serial, result),
            Msg::ChangedPage(space, before, result) => {
                if let Ok(page) = result
                    && self.shown(&space, &page.id)
                    && matches!(&self.page, Some(Load::Ready(p)) if p.updated_at == before)
                    && page.updated_at != before
                    && self.saving == 0
                    && !self.pending()
                    && self.editing.is_none()
                    && self.queued.is_empty()
                    && self.notice.is_none()
                {
                    self.page = Some(Load::Ready(page));
                    self.rebuild();
                }
            }
            Msg::Restored(Some(api)) if matches!(self.phase, Phase::Starting) => {
                self.signed_in(api)
            }
            Msg::Restored(_) => {
                if matches!(self.phase, Phase::Starting) {
                    self.phase = Phase::SignedOut { error: None };
                }
            }
            Msg::SignInOpened(url) => {
                if let Phase::SigningIn { url: shown } = &mut self.phase {
                    *shown = Some(url);
                }
            }
            Msg::SignedIn(Ok(api)) => self.signed_in(api),
            Msg::SignedIn(Err(error)) => self.phase = Phase::SignedOut { error: Some(error) },
            Msg::Spaces(Ok((me, spaces))) => {
                for space in &spaces {
                    self.pages.entry(space.id.clone()).or_insert(Load::Loading);
                    self.load_pages(space.id.clone());
                }
                // Reopen the Space home shown last, if it's still there.
                if let Some(Place::Home(space)) = &self.reopen {
                    let space = space.clone();
                    self.reopen = None;
                    if self.here().is_none() && spaces.iter().any(|s| s.id == space) {
                        self.open_home(&space);
                    }
                }
                self.me = Some(me);
                self.spaces = Load::Ready(spaces);
                // Editing depends on the role.
                self.rebuild();
            }
            Msg::Spaces(Err(error)) => {
                if let Some(message) = self.failed(error) {
                    self.spaces = Load::Failed(message);
                }
            }
            Msg::Pages(space, result) => {
                let load = match result {
                    Ok(pages) => Load::Ready(pages),
                    Err(error) => match self.failed(error) {
                        Some(message) => Load::Failed(message),
                        None => return,
                    },
                };
                // Reopen the page shown last, if it's still there.
                if let Some(Place::Page(sp, id)) = self.reopen.clone()
                    && sp == space
                {
                    self.reopen = None;
                    if self.here().is_none()
                        && let Load::Ready(pages) = &load
                        && pages.iter().any(|p| p.id == id)
                    {
                        self.select(sp, id);
                    }
                }
                self.pages.insert(space, load);
            }
            Msg::Page(space, page, result) => {
                if !self.shown(&space, &page) {
                    return;
                }
                self.page = match result {
                    Ok(page) => Some(Load::Ready(page)),
                    Err(error) => self.failed(error).map(Load::Failed),
                };
                self.rebuild();
            }
            Msg::Saved {
                space,
                page,
                run,
                anchor,
                sent,
                renamed,
                result,
            } => {
                self.saving = self.saving.saturating_sub(1);
                if renamed && result.is_ok() {
                    self.load_pages(space.clone());
                }
                if !self.shown(&space, &page) {
                    return;
                }
                // Don't navigate to a linked source over a failed save:
                // the notice on this page holds the person's unsaved text.
                if result.is_err() {
                    self.open_due = None;
                    self.reveal_page();
                }
                let text = sent.join("\n\n");
                match result {
                    Ok(updated) => {
                        if let Some(key) = run {
                            self.rebase(key, anchor.as_deref(), &sent, &updated);
                        }
                        // Tables build on the revs the server has now.
                        for segment in &mut self.segments {
                            if let Segment::Table(t) = segment
                                && let Some(b) = updated.blocks.iter().find(|b| b.id == t.id())
                            {
                                t.block = b.clone();
                            }
                        }
                        self.page = Some(Load::Ready(updated));
                        self.stale = true;
                    }
                    Err(_) if self.table_due.take().is_some() => {
                        self.queued.retain(|q| !matches!(q, Queued::Table));
                        self.notice = Some("Couldn't add the table. Try again.".into());
                    }
                    Err(api::Error::Conflict(_)) => {
                        // Keep the person's text where they can copy it, and
                        // show the page as it is now.
                        self.notice = Some(format!(
                            "Not saved: someone else changed this part of the page since you \
                             opened it. The page now shows their version. Your text:\n\n{text}"
                        ));
                        self.segments.clear();
                        self.load_page();
                    }
                    Err(error) => {
                        if let Some(message) = self.failed(error) {
                            self.notice =
                                Some(format!("Not saved: {message} Your text:\n\n{text}"));
                        }
                    }
                }
            }
            Msg::Version(result) => {
                self.saving = self.saving.saturating_sub(1);
                match result {
                    Ok(Some(commit)) => {
                        self.notice = Some(format!(
                            "Saved a version ({}).",
                            &commit[..7.min(commit.len())]
                        ))
                    }
                    Ok(None) => self.notice = Some("No new changes to save.".into()),
                    Err(error) => {
                        if let Some(message) = self.failed(error) {
                            self.notice = Some(format!("Couldn't save a version: {message}"));
                        }
                    }
                }
            }
            Msg::Converted {
                space,
                page,
                to,
                result,
            } => {
                self.saving = self.saving.saturating_sub(1);
                if !self.shown(&space, &page) {
                    return;
                }
                match result {
                    Ok(updated) => {
                        self.notice = Some(format!(
                            "This page is {} now.",
                            if to == "rich" {
                                "rich"
                            } else {
                                "simple Markdown"
                            }
                        ));
                        self.page = Some(Load::Ready(updated));
                        self.segments.clear();
                        self.rebuild();
                    }
                    Err(api::Error::Refused(message)) if message.contains("loses") => {
                        self.convert_refused = Some(message);
                    }
                    Err(error) => {
                        if let Some(message) = self.failed(error) {
                            self.notice = Some(format!("Couldn't convert the page: {message}"));
                        }
                    }
                }
            }
            Msg::Created(space, Ok(page)) => {
                self.creating = false;
                self.reveal_page();
                self.load_pages(space.clone());
                self.notice = None;
                self.selected = Some((space, page.id.clone()));
                let untitled = page.title == "Untitled";
                self.page = Some(Load::Ready(page));
                self.segments.clear();
                self.rebuild();
                // An untitled page selects its heading, so typing names it;
                // a named one puts the caret after it, to start writing.
                if let Some(Segment::Run(run)) = self.segments.first_mut() {
                    let end = run.edit.line_range(0).end;
                    if untitled {
                        run.edit.set_selection(0, end);
                    } else {
                        run.edit.set_caret(run.edit.text.len());
                    }
                    self.active = Some(run.key);
                    self.focus_due = Some(format!("run/{}", run.key));
                }
            }
            Msg::Created(_, Err(error)) => {
                self.creating = false;
                self.reveal_page();
                if let Some(message) = self.failed(error) {
                    self.notice = Some(format!("Couldn't create a page: {message}"));
                }
            }
            Msg::Home(space, result) => {
                let Some(home) = self.home.as_mut().filter(|h| h.space == space) else {
                    return;
                };
                match result {
                    Ok((archived, todos)) => {
                        let mut counts = HashMap::new();
                        for group in todos.iter().filter(|g| g.space.id == space) {
                            for page in &group.pages {
                                let open = page.todos.iter().filter(|t| !t.checked).count();
                                let topic = page.path.split('/').next().unwrap_or(&page.path);
                                *counts.entry(topic.to_string()).or_insert(0) += open;
                            }
                        }
                        home.archived = Some(archived);
                        home.todos = Some(counts);
                    }
                    Err(error) => {
                        if let Some(message) = self.failed(error) {
                            self.notice = Some(format!("Couldn't load the topics: {message}"));
                        }
                    }
                }
            }
            Msg::TopicChanged(space, result) => {
                if let Err(error) = result
                    && let Some(message) = self.failed(error)
                {
                    self.notice = Some(format!("Couldn't change the topic: {message}"));
                }
                if self.home.as_ref().is_some_and(|h| h.space == space) {
                    self.load_home();
                } else {
                    self.load_pages(space);
                }
            }
            Msg::Moved {
                space,
                from,
                notice,
                result,
            } => {
                self.load_pages(space.clone());
                if self.home.as_ref().is_some_and(|h| h.space == space) {
                    self.load_home();
                }
                match result {
                    // The page shown moved if it or a page above it did.
                    Ok(moved) => {
                        if let Some(notice) = notice {
                            self.undo = Some(Undo {
                                notice,
                                action: UndoAction::MoveBack {
                                    space: space.clone(),
                                    id: moved.id.clone(),
                                    path: from.clone(),
                                },
                                due: None,
                                held: false,
                            });
                        }
                        if let Some(Load::Ready(page)) = &mut self.page
                            && self.selected.as_ref().is_some_and(|(sp, _)| sp == &space)
                            && let Some(rest) = page.path.strip_prefix(&from)
                            && (rest.is_empty() || rest.starts_with('/'))
                        {
                            page.path = format!("{}{rest}", moved.path);
                        }
                    }
                    Err(error) => {
                        if let Some(message) = self.failed(error) {
                            self.notice = Some(format!("Couldn't move the page: {message}"));
                        }
                    }
                }
            }
            Msg::Archived {
                space,
                id,
                notice,
                result,
            } => {
                match result {
                    Ok(_) => {
                        // The page shown went with it: show its Space's home.
                        let topic = self.page_path(&space, &id);
                        let shown = match &self.page {
                            Some(Load::Ready(p))
                                if self.selected.as_ref().is_some_and(|(s, _)| *s == space) =>
                            {
                                Some(p.path.clone())
                            }
                            _ => None,
                        };
                        if let (Some(t), Some(p)) = (topic, shown)
                            && (p == t || p.starts_with(&format!("{t}/")))
                        {
                            self.open_home(&space);
                        }
                        self.undo = Some(Undo {
                            notice,
                            action: UndoAction::Restore {
                                space: space.clone(),
                                id,
                            },
                            due: None,
                            held: false,
                        });
                    }
                    Err(error) => {
                        if let Some(message) = self.failed(error) {
                            self.notice = Some(format!("Couldn't archive the topic: {message}"));
                        }
                    }
                }
                if self.home.as_ref().is_some_and(|h| h.space == space) {
                    self.load_home();
                } else {
                    self.load_pages(space);
                }
            }
            Msg::Searched(query, result) => match result {
                Ok(hits) => self.searched(query, hits),
                Err(error) => {
                    // An empty list says "No pages match"; a lost session signs out.
                    if self.failed(error).is_some() {
                        self.searched(query, Vec::new());
                    }
                }
            },
            Msg::TodoAdded(text, result) => match result {
                Ok(added) => {
                    if self.home.as_ref().is_some_and(|h| h.space == added.space) {
                        self.load_home();
                    }
                    // The page shown has a new to-do: show it, unless edits
                    // are on their way, which bring the page back anyway.
                    if self.shown(&added.space, &added.page.id)
                        && self.saving == 0
                        && !self.pending()
                    {
                        let (space, page) = (added.space, added.page.id);
                        self.call(move |api| {
                            let result = api.page(&space, &page);
                            Msg::Page(space, page, result)
                        });
                    }
                }
                Err(error) => {
                    if let Some(message) = self.failed(error)
                        && let Some(capture) = &mut self.capture
                    {
                        capture.added.retain(|t| *t != text);
                        capture.error = Some(format!("Couldn't add “{text}”: {message}"));
                    }
                }
            },
            Msg::Attachment(src, Ok(bytes)) => {
                if let Some(cache) = &self.cache {
                    self.images.insert(src.clone(), cache.load(bytes));
                    self.decoding.insert(src);
                }
            }
            Msg::Attachment(src, Err(error)) => {
                // It draws as a broken image; a later page load tries again.
                self.requested.remove(&src);
                eprintln!("notes: couldn't load {src}: {error}");
            }
            Msg::Uploaded {
                space,
                page,
                names,
                failed,
                result,
            } => {
                for name in &names {
                    if let Some(i) = self.uploads.iter().position(|n| n == name) {
                        self.uploads.remove(i);
                    }
                }
                if !self.shown(&space, &page) {
                    return;
                }
                match result {
                    Ok(updated) => {
                        self.page = Some(Load::Ready(updated));
                        self.stale = true;
                        self.notice = failed;
                    }
                    Err(error) => {
                        if let Some(message) = self.failed(error) {
                            self.notice = Some(message);
                        }
                    }
                }
            }
        }
    }
}

/// "Archived “Pymble first term” with 3 pages and 2 to-dos": what an
/// archived topic took with it, counting its pages and open to-dos.
fn archived_notice(title: &str, pages: usize, todos: usize) -> String {
    let count = |n: usize, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
    let with = match (pages, todos) {
        (0, 0) => String::new(),
        (p, 0) => format!(" with {}", count(p, "page")),
        (0, t) => format!(" with {}", count(t, "to-do")),
        (p, t) => format!(" with {} and {}", count(p, "page"), count(t, "to-do")),
    };
    format!("Archived “{title}”{with}")
}

/// An object block's Markdown source, for editing: a simple block's text,
/// or a rich code block with a language as a fenced block, as the server
/// derives it.
pub fn object_source(b: &api::Block) -> String {
    if b.kind() != "code" {
        return b.text.clone();
    }
    let lang = b.rest.get("lang").and_then(|l| l.as_str()).unwrap_or("");
    let longest = b.text.split(|c| c != '`').map(str::len).max().unwrap_or(0);
    let fence = "`".repeat(3.max(longest + 1));
    format!("{fence}{lang}\n{}\n{fence}", b.text)
}

/// The content type of an image file Notes can show, by its extension.
fn image_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        _ => return None,
    })
}

/// An image's alt text: its file name without the extension or brackets.
fn alt_text(name: &str) -> String {
    let stem = Path::new(name)
        .file_stem()
        .map_or(name.into(), |s| s.to_string_lossy().into_owned());
    stem.chars()
        .filter(|c| !matches!(c, '[' | ']' | '\n'))
        .collect()
}

/// The attachment images a block shows, as written: `att:<id>`.
pub fn attachment_srcs(markdown: &str) -> Vec<String> {
    markdown
        .match_indices("att:")
        .filter_map(|(i, _)| {
            let id: String = markdown[i + 4..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect();
            (!id.is_empty()).then(|| format!("att:{id}"))
        })
        .collect()
}

/// Makes the caret's line a to-do at `level`: a paragraph with a checkbox.
fn make_todo(e: &mut TextEdit, level: u8) {
    let caret = e.focus;
    if doc::todo_line(e, caret).is_some() {
        return;
    }
    let start = e.text[..caret].rfind('\n').map_or(0, |i| i + 1);
    e.set_block(Block::Paragraph);
    let (id, label) = doc::todo_pill(Todo {
        checked: false,
        level,
    });
    e.set_caret(start);
    e.insert_pill(id, &label);
    e.set_caret(caret + label.len());
}

/// `[] ` or `[ ] ` typed at a line's start makes it a to-do, as `- ` makes a
/// bullet.
fn todo_shortcut(e: &mut TextEdit) {
    let caret = e.focus;
    if e.anchor != caret {
        return;
    }
    let start = e.text[..caret].rfind('\n').map_or(0, |i| i + 1);
    let typed = &e.text[start..caret];
    let line = e.line_of_byte(caret);
    let kind = e.blocks().get(line).copied().unwrap_or(Block::Paragraph);
    if (typed == "[] " || typed == "[ ] ") && matches!(kind, Block::Paragraph | Block::Bullet(_)) {
        let level = match kind {
            Block::Bullet(l) => l,
            _ => 0,
        };
        e.set_selection(start, caret);
        e.insert("");
        make_todo(e, level);
    }
}

/// Asks for an image file and uploads it into the page.
pub fn pick_image(tx: &mut Tx) {
    let options = rune::FileDialogOptions {
        title: "Insert image".into(),
        ..Default::default()
    }
    .filter("Images", &["png", "jpg", "jpeg", "gif", "webp", "svg"]);
    tx.open_file(options, |s: &mut State, result, _| {
        if let Ok(Some(path)) = result {
            s.upload(vec![Source::File(path)]);
        }
    });
}

fn setup(s: &mut State, waker: Waker) {
    s.cache = Some(ImageCache::new(waker.clone()));
    s.waker = Some(waker);
    // Headless runs (snapshots, scenes) stay off the network, Keychain and
    // the place file.
    if rune::is_headless() {
        return;
    }
    s.place_file = std::env::var_os("HOME").map(|home| {
        PathBuf::from(home).join("Library/Application Support/education.outlearn.notes/mac.json")
    });
    s.reopen = s
        .place_file
        .as_ref()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok());
    s.desk_file = s
        .place_file
        .as_ref()
        .map(|path| path.with_file_name("mac-desk.json"));
    if let Some(desk) = s
        .desk_file
        .as_ref()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| serde_json::from_slice::<Desk>(&bytes).ok())
    {
        s.sidebar.set_width(desk.sidebar);
        s.desk = desk;
        s.desk_seen = desk;
    }
    s.spawn(|| Msg::Restored(Api::restore().map(Arc::new)));
}

/// App-wide shortcuts, before any field sees them: ⌘K, ⌘[, ⌘], ⌘N, and ⌘1,
/// ⌘2 and ⌘3 for chat, both and the page.
fn on_key_capture(s: &mut State, ev: &KeyEvent, _: &mut Tx) -> bool {
    if !matches!(s.phase, Phase::SignedIn) || ev.mods.shift || ev.mods.alt || ev.mods.ctrl {
        return false;
    }
    if ev.is_command('k') {
        if s.palette.is_some() {
            s.close_palette();
        } else {
            s.capture = None;
            s.open_palette(false);
        }
    } else if ev.is_command('[') {
        s.go_back();
    } else if ev.is_command(']') {
        s.go_forward();
    } else if ev.is_command('n') {
        s.new_page();
    } else if ev.is_command('1') {
        s.show_chat_alone();
    } else if ev.is_command('2') {
        s.desk.both = true;
    } else if ev.is_command('3') {
        s.show_page_alone();
    } else {
        return false;
    }
    true
}

/// ⌃⌥T from any app: brings Guillam forward with quick capture open.
fn capture_shortcut(s: &mut State, tx: &mut Tx) {
    if matches!(s.phase, Phase::SignedIn) {
        s.open_capture();
    }
    tx.focus_window("main");
}

/// A focused editor holding `text`, with the caret at its end.
fn focused(text: &str) -> TextEdit {
    let mut edit = TextEdit::new(text);
    edit.anchor = edit.text.len();
    edit.focus = edit.text.len();
    edit.focused = true;
    edit
}

/// ⌘S saves everything, then a version.
fn on_key(s: &mut State, ev: &KeyEvent, _: &mut Tx) -> bool {
    if ev.is_command('s') && s.can_edit() {
        s.save_now();
        return true;
    }
    false
}

fn poll(s: &mut State, clock: f64, tx: &mut Tx) -> bool {
    let mut changed = false;
    while let Ok(msg) = s.receive.try_recv() {
        s.receive(msg);
        changed = true;
    }
    changed |= s.guillam_poll(clock, tx);
    s.keep_desk(clock, tx);
    // Markdown draws an image only once it has decoded; the cache's waker
    // brings us here then.
    let decoding = s.decoding.len();
    s.decoding
        .retain(|src| s.images.get(src).is_some_and(|image| !image.is_ready()));
    changed |= s.decoding.len() != decoding;
    if let Some(key) = s.focus_due.take() {
        tx.focus(key, false);
        changed = true;
    }
    let (searching, search_at) = s.palette_poll(clock);
    changed |= searching;
    if let Some(at) = search_at {
        tx.wake_at(at);
    }
    // The Undo notice goes after its time, unless the pointer is on it.
    if let Some(undo) = &mut s.undo {
        let due = *undo.due.get_or_insert(clock + UNDO_FOR);
        if clock >= due && !undo.held {
            s.undo = None;
            changed = true;
        } else if !undo.held {
            tx.wake_at(due);
        }
    }
    if s.saving == 0 {
        changed |= s.save_due(clock);
    }
    // A clicked page link opens once nothing is left unsaved.
    if s.saving == 0
        && !s.pending()
        && let Some((space, page)) = s.open_due.take()
    {
        s.select(space, page);
        s.reveal_page();
        changed = true;
    }
    let next = s
        .segments
        .iter()
        .filter_map(|seg| match seg {
            Segment::Run(run) => run.changed,
            Segment::Table(t) => t.changed,
            Segment::Object(_) => None,
        })
        .reduce(f64::min);
    match next {
        Some(t) => tx.wake_at(t.max(clock - SAVE_AFTER) + SAVE_AFTER),
        // Pick up what the server returned, once nothing is unsaved.
        None if s.stale && s.saving == 0 && s.queued.is_empty() => {
            s.rebuild();
            changed = true;
        }
        None => {}
    }
    changed
}

/// A stand-in for the sample page's diagram.
fn sample_png() -> Option<Vec<u8>> {
    let (w, h) = (640u32, 240u32);
    let mut rgba = Vec::with_capacity((w * h * 4) as usize);
    for y in 0..h {
        for x in 0..w {
            let boxed = (80..160).contains(&y)
                && [40u32, 240, 440].iter().any(|&a| (a..a + 160).contains(&x));
            let (r, g, b) = if boxed {
                (236, 240, 248)
            } else {
                (40 + x * 60 / w, 70 + y * 40 / h, 140 + x * 80 / w)
            };
            rgba.extend([r as u8, g as u8, b as u8, 255]);
        }
    }
    rune::ClipboardImage::from_rgba(w, h, &rgba).map(|image| image.png().to_vec())
}

/// Sample data for headless scenes, from the page-format fixtures.
/// The personal Space's home, with topics as Myles has them (example data).
fn home_sample(s: &mut State) {
    sample(s);
    let page = |id: &str, path: &str, title: &str, at: &str, by: &str| PageSummary {
        id: id.into(),
        path: path.into(),
        title: title.into(),
        archived: false,
        updated_at: at.into(),
        updated_by: Some(by.into()),
    };
    s.pages.insert(
        "sp_personal".into(),
        Load::Ready(vec![
            page(
                "pg_3k9x2m7q",
                "notes-app",
                "Notes app",
                "2026-12-29T09:12:00Z",
                "Myles",
            ),
            page(
                "pg_a1b2c3d4",
                "notes-app/imported",
                "Imported",
                "2026-12-04T07:59:06Z",
                "Myles",
            ),
            page(
                "pg_or000001",
                "outlearn-reflections",
                "Outlearn reflections",
                "2026-12-28T03:00:00Z",
                "Myles",
            ),
            page(
                "pg_or000002",
                "outlearn-reflections/a-year-of-ai",
                "Draft: a year of AI at Knox",
                "2026-12-28T03:00:00Z",
                "Myles",
            ),
            page(
                "pg_or000003",
                "outlearn-reflections/ideas",
                "Ideas",
                "2026-12-20T03:00:00Z",
                "Myles",
            ),
            page(
                "pg_py000001",
                "pymble-early-thoughts",
                "Pymble early thoughts",
                "2026-12-27T22:30:00Z",
                "Myles",
            ),
            page(
                "pg_td000001",
                INBOX,
                "To-dos",
                "2026-12-29T23:40:00Z",
                "Myles",
            ),
            page(
                "pg_y9000001",
                "year-9-camp",
                "Year 9 camp",
                "2026-12-29T05:00:00Z",
                "Assistant for Myles",
            ),
        ]),
    );
    s.open_home("sp_personal");
    if let Some(home) = &mut s.home {
        home.todos = Some(HashMap::from([
            ("notes-app".into(), 3),
            ("outlearn-reflections".into(), 1),
            ("pymble-early-thoughts".into(), 4),
            (INBOX.into(), 7),
            ("year-9-camp".into(), 2),
        ]));
        home.archived = Some(vec![PageSummary {
            archived: true,
            ..page(
                "pg_old00001",
                "term-4-reports",
                "Term 4 reports",
                "2026-12-12T01:00:00Z",
                "Myles",
            )
        }]);
        home.open.insert("pg_or000001".into());
    }
}

fn sample(s: &mut State) {
    let space = |id: &str, kind: &str, name: &str| Space {
        id: id.into(),
        kind: kind.into(),
        name: name.into(),
        role: "owner".into(),
    };
    let summary = |id: &str, path: &str, title: &str| PageSummary {
        id: id.into(),
        path: path.into(),
        title: title.into(),
        ..Default::default()
    };
    s.phase = Phase::SignedIn;
    // The page's own scenes and tests give it the window.
    s.show_page_alone();
    s.me = Some(Me {
        email: "myles@example.com".into(),
        name: "Myles".into(),
    });
    s.spaces = Load::Ready(vec![
        space("sp_personal", "personal", "Myles's notes"),
        space("sp_team", "team", "Notes team"),
    ]);
    s.pages.insert(
        "sp_personal".into(),
        Load::Ready(vec![
            summary("pg_3k9x2m7q", "notes-app", "Notes app"),
            summary("pg_a1b2c3d4", "notes-app/imported", "Imported"),
            summary("pg_00000000", "welcome", "Welcome"),
        ]),
    );
    s.pages.insert(
        "sp_team".into(),
        Load::Ready(vec![summary("pg_zz99yy88", "plans", "Plans: 2027")]),
    );
    s.selected = Some(("sp_personal".into(), "pg_3k9x2m7q".into()));
    #[derive(serde::Deserialize)]
    struct Fixture {
        title: String,
        tags: Vec<String>,
        blocks: Vec<api::Block>,
    }
    let fixture: Fixture =
        serde_json::from_str(include_str!("../../spec/fixtures/canonical.json")).expect("fixture");
    s.page = Some(Load::Ready(Page {
        id: "pg_3k9x2m7q".into(),
        path: "notes-app".into(),
        title: fixture.title,
        tags: fixture.tags,
        updated_at: "2026-12-04T07:59:06.541Z".into(),
        updated_by: Some("Myles".into()),
        format: "simple".into(),
        blocks: fixture.blocks,
        todos: Vec::new(),
    }));
    s.rebuild();
    if let Some(png) = sample_png() {
        s.send
            .send(Msg::Attachment("att:at_5h2k8d0w".into(), Ok(png)))
            .ok();
    }
}

/// The sample page as a rich page, from the shared rich fixture.
fn rich_sample(s: &mut State) {
    sample(s);
    #[derive(serde::Deserialize)]
    struct Fixture {
        title: String,
        tags: Vec<String>,
        blocks: Vec<api::Block>,
    }
    let fixture: Fixture =
        serde_json::from_str(include_str!("../../spec/fixtures/rich/basic.json")).expect("fixture");
    s.page = Some(Load::Ready(Page {
        id: "pg_3k9x2m7q".into(),
        path: "notes-app".into(),
        title: fixture.title,
        tags: fixture.tags,
        updated_at: "2026-12-04T07:59:06.541Z".into(),
        updated_by: Some("Myles".into()),
        format: "rich".into(),
        blocks: fixture.blocks,
        todos: Vec::new(),
    }));
    s.segments.clear();
    s.rebuild();
}

/// A page of nested to-dos with notes and links.
fn todos_sample(s: &mut State) {
    rich_sample(s);
    if let Some(Load::Ready(page)) = &mut s.page {
        page.title = "Podcast".into();
        page.blocks = serde_json::from_value(serde_json::json!([
            {"id": "t0", "rev": 1, "type": "heading", "level": 1, "text": "Podcast"},
            {"id": "t1", "rev": 1, "type": "todo", "text": "Start an Ed tech podcast"},
            {"id": "t2", "rev": 1, "type": "todo", "level": 1, "text": "Pick a host for the files",
             "notes": {"text": "Transistor looks simplest: https://transistor.example/pricing\nAsk what Sam pays, and whether the school's plan would cover a second show without a new contract.",
                       "marks": [{"from": 71, "to": 74, "type": "bold"}]}},
            {"id": "t3", "rev": 1, "type": "todo", "level": 2, "text": "Compare three", "checked": true},
            {"id": "t4", "rev": 1, "type": "todo", "level": 3, "text": "Check export",
             "notes": {"text": "RSS, and the audio itself"}},
            {"id": "t5", "rev": 1, "type": "todo", "level": 1, "text": "Name it"},
            {"id": "t6", "rev": 1, "type": "bullet", "level": 2, "text": "Short, and easy to say"},
            {"id": "t7", "rev": 1, "type": "todo", "text": "2027 predictions, something like https://lnkd.example/p/guk4iWrM"},
            {"id": "t8", "rev": 1, "type": "paragraph", "text": "See the trailer notes for more.",
             "marks": [{"from": 8, "to": 21, "type": "link", "url": "https://trailer.example"}]},
        ]))
        .expect("blocks");
    }
    s.segments.clear();
    s.rebuild();
}

/// The rich sample page with `typed` typed at the end of its first run.
fn typing_in_rich_sample(s: &mut State, typed: &str) {
    rich_sample(s);
    if let Some(Segment::Run(run)) = s.segments.first_mut() {
        run.edit.set_caret(run.edit.text.len());
        run.edit.set_block(Block::Paragraph);
        run.edit.insert(typed);
        run.edit.focused = true;
        s.active = Some(run.key);
        s.focus_due = Some(format!("run/{}", run.key));
    }
}

/// The sample page with its first run focused and "first" selected.
fn focused_sample(s: &mut State) {
    sample(s);
    if let Some(Segment::Run(run)) = s.segments.first_mut() {
        let at = run.edit.text.find("first").unwrap_or(0);
        run.edit.set_selection(at, at + "first".len());
        run.edit.toggle_mark(rune::Mark::Bold);
        s.active = Some(run.key);
        s.focus_due = Some(format!("run/{}", run.key));
    }
}

fn main() {
    if cfg!(target_os = "ios") || std::env::var_os("NOTES_PHONE").is_some() {
        return phone::run();
    }
    let spec = AppSpec {
        setup: Some(setup),
        poll: Some(poll),
        on_key: Some(on_key),
        scenes: &[
            ("signed-out", |s| s.phase = Phase::SignedOut { error: None }),
            ("signing-in", |s| {
                s.phase = Phase::SigningIn {
                    url: Some("https://notes.example.com/authorize?client_id=…".into()),
                }
            }),
            ("page", sample),
            ("guillam", |s| guillam::sample(s, false)),
            ("guillam-empty", |s| guillam::sample(s, true)),
            ("guillam-chat", |s| {
                guillam::sample(s, false);
                s.show_chat_alone();
            }),
            ("guillam-page", |s| {
                guillam::sample(s, false);
                s.show_page_alone();
            }),
            ("guillam-followups", guillam::sample_followups),
            ("guillam-memory", guillam::sample_memory),
            ("guillam-unsent", guillam::sample_unsent),
            ("rich-page", |s| {
                rich_sample(s);
                if let Some(Segment::Run(run)) = s.segments.first_mut() {
                    let at = run.edit.text.find("red").unwrap_or(0);
                    run.edit.set_selection(at, at + 3);
                    s.active = Some(run.key);
                    s.focus_due = Some(format!("run/{}", run.key));
                }
            }),
            ("todos", todos_sample),
            ("todos-ticked", |s| {
                todos_sample(s);
                let Some(Segment::Run(run)) = s.segments.first() else {
                    return;
                };
                let id = run.edit.pills().next().map(|(_, id)| id.to_string());
                let key = run.key;
                s.pill_pressed(key, &id.unwrap_or_default(), 0.0);
            }),
            ("slash-menu", |s| typing_in_rich_sample(s, "\n/")),
            ("caret", |s| typing_in_rich_sample(s, "")),
            ("link-field", |s| {
                rich_sample(s);
                if let Some(Segment::Run(run)) = s.segments.first_mut() {
                    let at = run.edit.text.find("red").unwrap_or(0);
                    run.edit.set_selection(at, at + 3);
                    s.active = Some(run.key);
                }
                s.link = Some(focused("wel"));
                s.link_at = Some((44.0, 22.0));
                s.focus_due = Some("link-url".into());
            }),
            ("titled", |s| {
                rich_sample(s);
                if let Some(Load::Ready(page)) = &mut s.page {
                    page.blocks.remove(0);
                }
                s.segments.clear();
                s.rebuild();
            }),
            ("table", |s| {
                rich_sample(s);
                s.table_focus("e5f8", 1, 1);
                s.focus_due = Some("cell/e5f8/1/1".into());
            }),
            // Three blocks selected, so the grip drags them all.
            ("selecting", |s| {
                rich_sample(s);
                if let Some(Segment::Run(run)) = s.segments.first_mut() {
                    let (one, two) = (run.edit.text.find("one"), run.edit.text.find("two"));
                    run.edit
                        .set_selection(one.unwrap_or(0), two.unwrap_or(0) + 3);
                    s.active = Some(run.key);
                    s.focus_due = Some(format!("run/{}", run.key));
                }
            }),
            ("dropping", |s| {
                rich_sample(s);
                let at = s
                    .segments
                    .iter()
                    .position(|seg| seg.first_id() == Some("c3d5"));
                s.drop_hint = at.map(|i| (i, false));
            }),
            ("page-picker", |s| typing_in_rich_sample(s, "\nSee [[")),
            ("convert-refused", |s| {
                rich_sample(s);
                s.convert_refused = Some(
                    "Converting to simple loses underline, text colour, image widths. Convert with force to go ahead.".into(),
                );
            }),
            ("rich", focused_sample),
            ("editing", |s| {
                sample(s);
                s.start_edit("b2e4");
            }),
            ("uploading", |s| {
                sample(s);
                s.uploads.push("Screenshot 2026-12-04.png".into());
            }),
            ("conflict", |s| {
                sample(s);
                s.notice = Some(
                    "Not saved: someone else changed this part of the page since you opened it. The page now shows their version. Your text:\n\nThe first paragraph, as I rewrote it.".into(),
                );
            }),
            ("loading", |s| {
                sample(s);
                s.page = Some(Load::Loading);
                s.segments.clear();
            }),
            ("home", home_sample),
            ("palette", |s| {
                home_sample(s);
                s.open_palette(false);
            }),
            ("palette-search", |s| {
                home_sample(s);
                s.open_palette(false);
                if let Some(p) = &mut s.palette {
                    p.query = focused("pym");
                    p.asked = "pym".into();
                    p.hits = vec![api::SearchHit {
                        space: "sp_personal".into(),
                        id: "pg_or000003".into(),
                        path: "outlearn-reflections/ideas".into(),
                        title: "Ideas".into(),
                        snippet: "…a reflection on the **Pymble** handover…".into(),
                    }];
                }
            }),
            ("palette-move", |s| {
                sample(s);
                let shown = s.page.take();
                home_sample(s);
                s.select("sp_personal".into(), "pg_or000002".into());
                s.page = shown;
                if let Some(Load::Ready(page)) = &mut s.page {
                    page.id = "pg_or000002".into();
                    page.path = "outlearn-reflections/a-year-of-ai".into();
                }
                s.open_palette(true);
            }),
            ("capture", |s| {
                sample(s);
                s.open_capture();
                if let Some(c) = &mut s.capture {
                    c.topic = Some((
                        "sp_personal".into(),
                        "pg_3k9x2m7q".into(),
                        "Notes app".into(),
                    ));
                    c.added = vec!["Email Sam about the Pymble handover".into()];
                    c.edit = focused("Book Year 9 camp bus");
                }
            }),
            ("undo", |s| {
                home_sample(s);
                s.undo = Some(Undo {
                    notice: archived_notice("Outlearn reflections", 2, 1),
                    action: UndoAction::Restore {
                        space: "sp_personal".into(),
                        id: "pg_or000001".into(),
                    },
                    due: None,
                    held: false,
                });
            }),
        ],
        min_size: Some((640.0, 400.0)),
        ..AppSpec::new("Guillam", (1280.0, 800.0), init, view::view)
    };
    let chrome = Chrome {
        full_size_content: true,
        traffic_lights: Some((16.0, 17.0)),
        drag_regions: true,
    };
    rune::App::new(spec)
        .chrome(chrome)
        .on_key_capture(on_key_capture)
        .global_shortcut_named(
            "ctrl+alt+t",
            "add-todo",
            "Add a to-do in Guillam",
            capture_shortcut,
        )
        .run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    fn state(role: &str) -> State {
        let mut state = init();
        sample(&mut state);
        if let Load::Ready(spaces) = &mut state.spaces {
            spaces[0].role = role.into();
        }
        state.rebuild();
        state
    }

    /// The sample page, as the server answers a write.
    fn a_page() -> Page {
        let mut s = init();
        sample(&mut s);
        match s.page {
            Some(Load::Ready(page)) => page,
            _ => unreachable!("the sample shows a page"),
        }
    }

    /// Shows the home sample's page `id` at `path`, as loaded.
    fn show(s: &mut State, id: &str, path: &str) {
        s.select("sp_personal".into(), id.into());
        s.page = Some(Load::Ready(Page {
            id: id.into(),
            path: path.into(),
            ..a_page()
        }));
    }

    fn runtime(role: &str) -> Runtime<State> {
        runtime_of(state(role))
    }

    fn runtime_of(state: State) -> Runtime<State> {
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut rt = Runtime::new(state, view::view, (1040.0, 680.0), env);
        rt.frame(0.0);
        rt
    }

    fn tap(rt: &mut Runtime<State>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no element {key}"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        for _ in 0..3 {
            rt.frame(1.0 / 60.0);
        }
    }

    fn run_keys(s: &State) -> Vec<usize> {
        s.segments
            .iter()
            .filter_map(|seg| match seg {
                Segment::Run(r) => Some(r.key),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_page_splits_into_rich_runs_and_objects() {
        let s = state("owner");
        let shape: Vec<String> = s
            .segments
            .iter()
            .map(|seg| match seg {
                Segment::Run(r) => format!("run {:?}", r.edit.text),
                Segment::Object(b) => format!("object {}", b.id),
                Segment::Table(t) => format!("table {}", t.id()),
            })
            .collect();
        assert_eq!(
            shape,
            [
                "run \"Notes app\\nThe first paragraph,\\nwhich runs over two lines.\"",
                "object b2e4",
                "object c3d5",
                "object d4e6",
                // Somewhere to type after the last object.
                "run \"\"",
            ]
        );
    }

    #[test]
    fn typing_in_a_run_becomes_block_edits_against_what_was_loaded() {
        let mut s = state("owner");
        let [first, last] = run_keys(&s)[..] else {
            panic!("two runs")
        };
        let edit = s.run_edit(first);
        edit.set_caret(edit.text.len());
        edit.insert(" Really.");
        s.changed(first, 0.0);
        let edit = s.run_edit(last);
        edit.insert("After the image.");
        s.changed(last, 0.5);

        // Not yet: typing hasn't paused long enough.
        assert!(s.due_edits(1.0).is_none());
        let (key, anchor, _, edits) = s.due_edits(1.3).expect("the first run is due");
        assert_eq!((key, anchor), (first, None));
        assert_eq!(
            edits,
            [Edit::Replace {
                block: "09c1".into(),
                text: "The first paragraph,\nwhich runs over two lines. Really.".into(),
                expect: "The first paragraph,\nwhich runs over two lines.".into(),
            }]
        );
        let (_, anchor, _, edits) = s.due_edits(2.0).expect("then the last");
        assert_eq!(anchor.as_deref(), Some("d4e6"));
        assert_eq!(
            edits,
            [Edit::Insert {
                id: None,
                after: Some("d4e6".into()),
                text: "After the image.".into(),
            }]
        );
        assert!(s.due_edits(9.0).is_none(), "nothing left");
    }

    #[test]
    fn typing_in_the_editor_starts_new_blocks_and_list_items() {
        use rune::{Key, Mods};
        let mut rt = runtime("owner");
        let first = run_keys(&rt.state)[0];
        tap(&mut rt, &format!("run/{first}"));
        let press = |rt: &mut Runtime<State>, key: Key| {
            rt.key(KeyEvent {
                key,
                mods: Mods::default(),
            });
            rt.frame(1.0 / 60.0);
        };
        rt.state.run_edit(first).set_caret(usize::MAX);
        for key in [Key::Enter, Key::Text("-".into()), Key::Text(" ".into())] {
            press(&mut rt, key);
        }
        for c in "one".chars() {
            press(&mut rt, Key::Text(c.into()));
        }
        press(&mut rt, Key::Enter);
        for c in "two".chars() {
            press(&mut rt, Key::Text(c.into()));
        }
        let run = rt.state.run(first).expect("the run");
        assert_eq!(
            run.written(),
            [
                "# Notes app",
                "The first paragraph,\nwhich runs over two lines.",
                "- one\n- two"
            ]
        );
        // On a simple page, [[ links a page in Markdown.
        press(&mut rt, Key::Enter);
        press(&mut rt, Key::Enter);
        for c in "See [[wel".chars() {
            press(&mut rt, Key::Text(c.into()));
        }
        press(&mut rt, Key::Enter);
        let run = rt.state.run(first).expect("the run");
        assert_eq!(
            run.written().last().unwrap(),
            "See [Welcome](notes:pg_00000000)"
        );
    }

    #[test]
    fn a_click_opens_an_objects_source_and_another_click_moves_the_editor() {
        let mut rt = runtime("owner");
        tap(&mut rt, "block/b2e4");
        let editing = rt.state.editing.as_ref().expect("an editor opens");
        assert_eq!(editing.id, "b2e4");
        assert_eq!(editing.edit.text, "- one\n- two\n\n  still two\n- three");
        assert!(rt.find("editor").is_some());

        tap(&mut rt, "block/c3d5");
        assert_eq!(
            rt.state.editing.as_ref().map(|e| e.id.as_str()),
            Some("c3d5")
        );
    }

    #[test]
    fn to_dos_the_slash_menu_and_page_links_write_rich_blocks() {
        use rune::{Key, Mods};
        let mut state = state("owner");
        rich_sample(&mut state);
        let mut rt = runtime_of(state);
        let first = run_keys(&rt.state)[0];
        tap(&mut rt, &format!("run/{first}"));
        let press = |rt: &mut Runtime<State>, key: Key, shift: bool| {
            rt.key(KeyEvent {
                key,
                mods: Mods {
                    shift,
                    ..Mods::default()
                },
            });
            rt.frame(1.0 / 60.0);
        };
        let typing = |rt: &mut Runtime<State>, text: &str| {
            for c in text.chars() {
                press(rt, Key::Text(c.into()), false);
            }
        };
        rt.state.run_edit(first).set_caret(usize::MAX);
        // Return after a to-do starts another; Return on an empty one moves it
        // out a level, then ends the list.
        for level in [1, 0] {
            press(&mut rt, Key::Enter, false);
            let edit = rt.state.run_edit(first);
            let todo = doc::todo_line(edit, edit.focus).map(|(todo, _)| todo.level);
            assert_eq!(todo, Some(level));
        }
        press(&mut rt, Key::Enter, false);
        let edit = rt.state.run_edit(first);
        assert!(doc::todo_line(edit, edit.focus).is_none());
        // "/to" and Return make a to-do; Tab nests it.
        typing(&mut rt, "/to");
        assert_eq!(rt.state.menu().map(|(_, q)| q.text), Some("to".into()));
        press(&mut rt, Key::Enter, false);
        typing(&mut rt, "milk");
        press(&mut rt, Key::Tab, false);
        // Then a page link from "[[".
        for _ in 0..3 {
            press(&mut rt, Key::Enter, false);
        }
        typing(&mut rt, "See [[wel");
        press(&mut rt, Key::Enter, false);
        assert!(rt.state.menu().is_none());
        // Clicking milk's checkbox ticks it.
        let id = rt
            .state
            .run(first)
            .and_then(|r| {
                r.edit
                    .pills()
                    .filter(|(_, id)| id.starts_with("todo:"))
                    .last()
                    .map(|(_, id)| id.to_string())
            })
            .expect("milk's checkbox");
        assert!(rt.state.pill_pressed(first, &id, 1.0));
        let written: Vec<serde_json::Value> = rt
            .state
            .run(first)
            .expect("the run")
            .written()
            .iter()
            .map(|c| serde_json::from_str(c).unwrap())
            .collect();
        assert_eq!(
            written[written.len() - 2..],
            [
                serde_json::json!({"type": "todo", "level": 1, "checked": true, "text": "milk"}),
                serde_json::json!({"type": "paragraph", "text": "See Welcome",
                    "marks": [{"from": 4, "to": 11, "type": "page", "page": "pg_00000000"}]}),
            ]
        );
    }

    #[test]
    fn dragging_a_grip_moves_its_block_and_cells_save_as_the_table() {
        let mut state = state("owner");
        rich_sample(&mut state);
        let env = Env {
            system_dark: true,
            scale: 2.0,
        };
        let mut rt = Runtime::new(state, view::view, (1040.0, 1100.0), env);
        rt.frame(0.0);
        // Drag the table's grip onto the top half of the code block.
        let (gx, gy) = rt.find("grip/e5f8").expect("the table's grip");
        let (_, cy) = rt.find("block/c3d5").expect("the code block");
        let to = cy - 10.0;
        rt.pointer_down(gx, gy);
        for step in 1..=10 {
            rt.pointer_move(gx, gy + (to - gy) * step as f32 / 10.0);
            rt.frame(1.0 / 60.0);
        }
        assert_eq!(rt.state.drop_hint.map(|(_, below)| below), Some(false));
        rt.pointer_up(gx, to);
        rt.frame(1.0 / 60.0);
        // It goes after the last block above the code: the nested to-do.
        assert!(matches!(&rt.state.queued[..],
            [Queued::Move { blocks, after }] if blocks == &["e5f8"] && after.as_deref() == Some("f6a2")));
        assert_eq!(rt.state.drop_hint, None);
        rt.state.queued.clear();

        // A text block drags by the grip beside the caret's line, though
        // pressing the grip takes focus from its editor.
        let first = run_keys(&rt.state)[0];
        tap(&mut rt, &format!("run/{first}"));
        let at = rt
            .state
            .run_edit(first)
            .text
            .find("two")
            .expect("the bullet");
        rt.update(|s, _| s.run_edit(first).set_caret(at));
        for _ in 0..3 {
            rt.frame(1.0 / 60.0);
        }
        let (gx, gy) = rt.find("grip/b2e6").expect("a grip beside \"two\"");
        let (tx, ty) = rt.find("cell/e5f8/0/0").expect("the table's first cell");
        rt.pointer_move(gx, gy);
        rt.frame(1.0 / 60.0);
        rt.pointer_down(gx, gy);
        for step in 1..=10 {
            let f = step as f32 / 10.0;
            rt.pointer_move(gx + (tx - gx) * f, gy + (ty - gy) * f);
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(tx, ty);
        rt.frame(1.0 / 60.0);
        // Onto the table's top half: after the block above the table.
        assert!(matches!(&rt.state.queued[..],
            [Queued::Move { blocks, after }] if blocks == &["b2e6"] && after.as_deref() == Some("e5f7")));
        assert_eq!(rt.state.grip_held, None);
        rt.state.queued.clear();

        // A selection across blocks drags them all, in page order, though it
        // was made upwards: from "two" back into "one".
        tap(&mut rt, &format!("run/{first}"));
        rt.update(|s, _| {
            let e = s.run_edit(first);
            let (one, two) = (e.text.find("one").unwrap(), e.text.find("two").unwrap());
            e.set_selection(two + 2, one + 1);
        });
        for _ in 0..3 {
            rt.frame(1.0 / 60.0);
        }
        let ids: Vec<String> = rt
            .state
            .grip_blocks(first)
            .iter()
            .map(|b| b.id.clone())
            .collect();
        assert_eq!(ids, ["b2e4", "b2e5", "b2e6"]);
        let (gx, gy) = rt
            .find("grip/b2e4")
            .expect("a grip beside the caret's line");
        let (_, cy) = rt.find("block/c3d5").expect("the code block");
        let to = cy + 10.0;
        rt.pointer_move(gx, gy);
        rt.frame(1.0 / 60.0);
        rt.pointer_down(gx, gy);
        for step in 1..=10 {
            rt.pointer_move(gx, gy + (to - gy) * step as f32 / 10.0);
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(gx, to);
        rt.frame(1.0 / 60.0);
        // Onto the code block's bottom half: all three go after it.
        assert!(matches!(&rt.state.queued[..],
            [Queued::Move { blocks, after }] if blocks == &["b2e4", "b2e5", "b2e6"]
                && after.as_deref() == Some("c3d5")));
        rt.state.queued.clear();
        // Dropped on one of themselves ("nested"), they stay put.
        let i = rt
            .state
            .segments
            .iter()
            .position(|seg| matches!(seg, Segment::Run(r) if r.key == first))
            .expect("the run");
        let nested = rt
            .state
            .run_edit(first)
            .text
            .find("nested")
            .expect("nested");
        rt.state.dropped(&ids, i, true, Some(nested));
        assert!(rt.state.queued.is_empty());

        // Typing in a cell saves the whole table, based on its rev.
        tap(&mut rt, "cell/e5f8/1/1");
        rt.state.cell_edit("e5f8", 1, 1).set_caret(usize::MAX);
        rt.key(KeyEvent {
            key: rune::Key::Text("!".into()),
            mods: rune::Mods::default(),
        });
        rt.frame(1.0 / 60.0);
        let (id, value, rev) = rt.state.due_table(100.0).expect("the table is due");
        assert_eq!((id.as_str(), rev), ("e5f8", 3));
        assert_eq!(value["rows"][1][1], serde_json::json!({"text": "a | b!"}));
        assert_eq!(value["align"], serde_json::json!([null, "right"]));
        // Its controls show once a cell is focused; a row goes in below it.
        tap(&mut rt, "table-row-below/e5f8");
        let (_, value, _) = rt.state.due_table(100.0).expect("saved at once");
        assert_eq!(value["rows"].as_array().map(Vec::len), Some(4));
        assert_eq!(value["rows"][2][0], serde_json::json!({"text": ""}));
        assert_eq!(value["widths"], serde_json::json!([0.6, 0.4]));

        // Dragging the border between the columns resizes the pair.
        let px = rt.state.table("e5f8").expect("the table").px;
        assert!(px > 100.0, "laid out: {px}");
        let (bx, by) = rt.find("col-border/e5f8/0").expect("the border");
        let to = bx - 0.2 * px;
        rt.pointer_down(bx, by);
        for step in 1..=10 {
            rt.pointer_move(bx + (to - bx) * step as f32 / 10.0, by);
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(to, by);
        rt.frame(1.0 / 60.0);
        let (_, value, _) = rt.state.due_table(100.0).expect("resized");
        assert_eq!(value["widths"], serde_json::json!([0.4, 0.6]));
        // The focused column's alignment: Centre, then Centre again clears it.
        tap(&mut rt, "table-centre/e5f8");
        let (_, value, _) = rt.state.due_table(100.0).expect("aligned");
        assert_eq!(value["align"], serde_json::json!([null, "center"]));
        tap(&mut rt, "table-centre/e5f8");
        let (_, value, _) = rt.state.due_table(100.0).expect("aligned");
        assert!(value.get("align").is_none());
        // A double click on the border makes the columns equal again.
        let (bx, by) = rt.find("col-border/e5f8/0").expect("the border");
        for _ in 0..2 {
            rt.pointer_down(bx, by);
            rt.pointer_up(bx, by);
        }
        rt.frame(1.0 / 60.0);
        let (_, value, _) = rt.state.due_table(100.0).expect("equal");
        assert!(value.get("widths").is_none());
    }

    #[test]
    fn a_new_page_is_named_in_the_sidebar_and_its_path_follows_the_name() {
        let none = HashSet::new();
        assert_eq!(
            slug("Pymble: early thoughts!", &none, None),
            "pymble-early-thoughts"
        );
        assert_eq!(slug("  --  ", &none, None), "page");
        let taken = HashSet::from(["notes-app/ideas", "notes-app/ideas-2"]);
        assert_eq!(
            slug("Ideas", &taken, Some("notes-app")),
            "notes-app/ideas-3"
        );
        assert_eq!(slug("Ideas", &taken, None), "ideas");

        let mut state = state("owner");
        // `-` sorts before `/`, so the server lists this between
        // notes-app and notes-app/imported.
        if let Some(Load::Ready(pages)) = state.pages.get_mut("sp_personal") {
            pages.insert(
                1,
                PageSummary {
                    id: "pg_dash".into(),
                    path: "notes-app-two".into(),
                    title: "Notes app two".into(),
                    ..Default::default()
                },
            );
        }
        let mut rt = runtime_of(state);
        let y = |rt: &Runtime<State>, key: &str| rt.find(key).expect(key).1;
        // The tree keeps a page's children under it.
        assert!(
            y(&rt, "page/sp_personal/pg_a1b2c3d4") < y(&rt, "page/sp_personal/pg_dash"),
            "imported sits under notes-app, before notes-app-two"
        );
        let type_text = |rt: &mut Runtime<State>, text: &str| {
            for c in text.chars() {
                rt.key(KeyEvent {
                    key: rune::Key::Text(c.into()),
                    mods: rune::Mods::default(),
                });
                rt.frame(1.0 / 60.0);
            }
        };
        let press = |rt: &mut Runtime<State>, key: rune::Key| {
            rt.key(KeyEvent {
                key,
                mods: rune::Mods::default(),
            });
            for _ in 0..3 {
                rt.frame(1.0 / 60.0);
            }
        };

        // Inside the page shown: the name field shows after its pages.
        tap(&mut rt, "new-inside/pg_3k9x2m7q");
        let at = y(&rt, "naming");
        assert!(
            at > y(&rt, "page/sp_personal/pg_a1b2c3d4") && at < y(&rt, "page/sp_personal/pg_dash")
        );
        type_text(&mut rt, "Ideas");
        let naming = rt.state.naming.as_ref().expect("naming");
        assert_eq!(rt.state.naming_path(naming), "notes-app/ideas");
        press(&mut rt, rune::Key::Escape);
        assert!(rt.state.naming.is_none() && rt.find("naming").is_none());

        // A new topic at the top of the Space: Return creates it.
        tap(&mut rt, "new-topic/sp_personal");
        type_text(&mut rt, "Pymble: early thoughts");
        let naming = rt.state.naming.as_ref().expect("naming");
        assert_eq!(rt.state.naming_path(naming), "pymble-early-thoughts");
        press(&mut rt, rune::Key::Enter);
        assert!(rt.state.naming.is_none());
        assert!(rt.state.creating, "the page is being created");
    }

    #[test]
    fn pages_drag_into_topics_and_to_the_top_of_their_space() {
        let mut state = state("owner");
        if let Some(Load::Ready(pages)) = state.pages.get_mut("sp_personal") {
            for (id, path) in [
                ("pg_clash", "welcome/imported"),
                ("pg_deep", "a/b/c/d/e/f/g"),
            ] {
                pages.push(PageSummary {
                    id: id.into(),
                    path: path.into(),
                    title: path.into(),
                    ..Default::default()
                });
            }
        }
        let drag = |id: &str, path: &str| PageDrag {
            space: "sp_personal".into(),
            id: id.into(),
            path: path.into(),
        };
        let (app, imported, welcome) = (
            drag("pg_3k9x2m7q", "notes-app"),
            drag("pg_a1b2c3d4", "notes-app/imported"),
            drag("pg_00000000", "welcome"),
        );
        let to = |s: &State, d: &PageDrag, target: Option<&str>| {
            s.page_move_path(d, "sp_personal", target)
        };
        // Into a topic, keeping its name unless that's taken there.
        assert_eq!(
            to(&state, &app, Some("pg_00000000")).as_deref(),
            Some("welcome/notes-app")
        );
        assert_eq!(
            to(&state, &imported, Some("pg_00000000")).as_deref(),
            Some("welcome/imported-2")
        );
        assert_eq!(to(&state, &imported, None).as_deref(), Some("imported"));
        // Not into itself or a page under it, nor where it is already.
        assert_eq!(to(&state, &app, Some("pg_3k9x2m7q")), None);
        assert_eq!(to(&state, &app, Some("pg_a1b2c3d4")), None);
        assert_eq!(to(&state, &imported, Some("pg_3k9x2m7q")), None);
        assert_eq!(to(&state, &welcome, None), None);
        // Paths go 8 deep, counting the pages that come along.
        assert_eq!(
            to(&state, &imported, Some("pg_deep")).as_deref(),
            Some("a/b/c/d/e/f/g/imported")
        );
        assert_eq!(
            to(&state, &welcome, Some("pg_deep")),
            None,
            "welcome/imported would be 9 deep"
        );
        // Only within its own Space, and only for an editor.
        assert_eq!(
            state.page_move_path(&welcome, "sp_team", Some("pg_zz99yy88")),
            None
        );

        let mut rt = runtime_of(state);
        let row = |id: &str| format!("page/sp_personal/{id}");
        let drag_to = |rt: &mut Runtime<State>, from: (f32, f32), to: (f32, f32)| {
            for step in 1..=10 {
                let f = step as f32 / 10.0;
                rt.pointer_move(from.0 + (to.0 - from.0) * f, from.1 + (to.1 - from.1) * f);
                rt.frame(1.0 / 60.0);
            }
        };
        // Imported's row, over Welcome: Welcome is outlined.
        let start = rt.find(&row("pg_a1b2c3d4")).unwrap();
        rt.pointer_down(start.0, start.1);
        let over = rt.find(&row("pg_00000000")).unwrap();
        drag_to(&mut rt, start, over);
        assert_eq!(
            rt.state.page_drop,
            Some(("sp_personal".into(), Some("pg_00000000".into())))
        );
        // Over Notes app, where it is already, nothing is.
        let parent = rt.find(&row("pg_3k9x2m7q")).unwrap();
        drag_to(&mut rt, over, parent);
        assert_eq!(rt.state.page_drop, None);
        // Over the Space's header: to the top.
        let (bx, by) = rt.find("new-topic/sp_personal").unwrap();
        drag_to(&mut rt, parent, (bx - 80.0, by));
        assert_eq!(rt.state.page_drop, Some(("sp_personal".into(), None)));
        // The other Space's pages don't take it.
        let team = rt.find("page/sp_team/pg_zz99yy88").unwrap();
        drag_to(&mut rt, (bx - 80.0, by), team);
        assert_eq!(rt.state.page_drop, None);
        rt.pointer_up(team.0, team.1);
        rt.frame(1.0 / 60.0);
        assert_eq!(rt.state.page_drop, None);
        // A click without a drag still opens the page.
        tap(&mut rt, &row("pg_00000000"));
        assert_eq!(
            rt.state.selected,
            Some(("sp_personal".into(), "pg_00000000".into()))
        );
    }

    #[test]
    fn a_space_home_lists_topics_and_renames_archives_and_restores_them() {
        assert_eq!(sydney_date("2026-12-29T13:30:00Z", 2026), "30 Dec");
        assert_eq!(sydney_date("2026-12-29T12:59:00Z", 2026), "29 Dec");
        // Standard time from 5 April 2026 (3am AEDT, 16:00 UTC on the 4th).
        assert_eq!(sydney_date("2026-06-30T14:00:00Z", 2026), "1 Jul");
        assert_eq!(sydney_date("2026-06-30T13:59:00Z", 2026), "30 Jun");
        assert_eq!(sydney_date("2026-04-04T15:59:00Z", 2026), "5 Apr");
        assert_eq!(sydney_date("2025-03-01T00:00:00Z", 2026), "1 Mar 2025");

        let mut state = state("owner");
        home_sample(&mut state);
        let mut rt = runtime_of(state);
        let y = |rt: &Runtime<State>, key: &str| rt.find(key).expect(key).1;
        // The inbox first, then by title; Imported sits under Notes app.
        let order = [
            "pg_td000001",
            "pg_3k9x2m7q",
            "pg_or000001",
            "pg_py000001",
            "pg_y9000001",
        ];
        for pair in order.windows(2) {
            assert!(
                y(&rt, &format!("topic-row/{}", pair[0]))
                    < y(&rt, &format!("topic-row/{}", pair[1]))
            );
        }
        assert!(
            rt.find("topic-page/pg_or000003").is_some(),
            "Outlearn's pages show"
        );
        assert!(
            rt.find("topic-page/pg_a1b2c3d4").is_none(),
            "Notes app's don't"
        );

        // Rename from the menu: a free path made from the new name.
        rt.update(|s, _| s.start_renaming("pg_or000001"));
        rt.frame(1.0 / 60.0);
        assert!(rt.find("topic-name/pg_or000001").is_some());
        assert_eq!(
            rt.state
                .rename_path("pg_or000001", "Pymble early thoughts")
                .as_deref(),
            Some("pymble-early-thoughts-2")
        );
        assert_eq!(
            rt.state
                .rename_path("pg_or000001", "Outlearn drafts")
                .as_deref(),
            Some("outlearn-drafts")
        );
        rt.update(|s, _| s.cancel_renaming());
        rt.frame(1.0 / 60.0);
        assert!(rt.find("topic-name/pg_or000001").is_none());

        // Archive acts at once, then offers Undo, saying what went with it.
        rt.update(|s, _| {
            s.receive(Msg::Archived {
                space: "sp_personal".into(),
                id: "pg_or000001".into(),
                notice: archived_notice("Outlearn reflections", 2, 1),
                result: Ok(a_page()),
            })
        });
        assert_eq!(
            rt.state.undo.as_ref().map(|u| u.notice.as_str()),
            Some("Archived “Outlearn reflections” with 2 pages and 1 to-do")
        );
        assert!(matches!(
            rt.state.undo.as_ref().map(|u| &u.action),
            Some(UndoAction::Restore { id, .. }) if id == "pg_or000001"
        ));
        rt.update(|s, _| s.undo());
        assert!(rt.state.undo.is_none());
        assert_eq!(archived_notice("Ideas", 0, 0), "Archived “Ideas”");
        assert_eq!(
            archived_notice("Ideas", 1, 0),
            "Archived “Ideas” with 1 page"
        );
        assert_eq!(
            archived_notice("Ideas", 0, 3),
            "Archived “Ideas” with 3 to-dos"
        );
        // The inbox has no menu; other topics do.
        assert!(rt.find("topic-actions/pg_td000001").is_none());
        assert!(rt.find("topic-actions/pg_or000001").is_some());

        // Archived topics fold away, each with Restore.
        assert!(rt.find("restore/pg_old00001").is_none());
        tap(&mut rt, "show-archived");
        assert!(rt.find("restore/pg_old00001").is_some());

        // Opening a topic leaves the home; its Space's header brings it back.
        tap(&mut rt, "topic/pg_py000001");
        assert!(rt.state.home.is_none());
        assert_eq!(
            rt.state.selected,
            Some(("sp_personal".into(), "pg_py000001".into()))
        );
        rt.update(|s, _| s.press_space("sp_personal"));
        assert_eq!(
            rt.state.home.as_ref().map(|h| h.space.as_str()),
            Some("sp_personal")
        );
        // Pressing it again only folds the Space's pages.
        rt.update(|s, _| s.press_space("sp_personal"));
        assert!(rt.state.home.is_some() && rt.state.collapsed.contains("sp_personal"));
    }

    #[test]
    fn the_palette_finds_pages_and_runs_actions_and_back_retraces_them() {
        let mut state = state("owner");
        home_sample(&mut state);
        let mut rt = runtime_of(state);
        let labels =
            |s: &State| -> Vec<String> { s.palette_items().into_iter().map(|i| i.label).collect() };
        let query = |rt: &mut Runtime<State>, q: &str| {
            rt.update(|s, _| {
                if let Some(p) = &mut s.palette {
                    p.query = focused(q);
                }
            })
        };

        // With no query: the page shown before, then actions with shortcuts.
        rt.update(|s, _| s.open_palette(false));
        for _ in 0..30 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.find("palette-query").is_some());
        let items = rt.state.palette_items();
        assert_eq!(items[0].label, "Notes app");
        assert!(
            items
                .iter()
                .any(|i| i.label == "Go back" && i.shortcut == "⌘[")
        );
        assert!(!items.iter().any(|i| i.label == "Go forward"));
        assert!(items.iter().any(|i| i.label == "Go to Notes team"));

        // Each word starts a word of the title, in any order.
        query(&mut rt, "ai ye");
        let items = rt.state.palette_items();
        assert_eq!(items[0].label, "Draft: a year of AI at Knox");
        assert_eq!(items[0].detail, "Myles's notes · Outlearn reflections");
        query(&mut rt, "go f");
        assert_eq!(labels(&rt.state), Vec::<String>::new());

        // Text hits follow titles, without repeating a page already listed,
        // and only for the query they answer.
        query(&mut rt, "pym");
        let hit = |id: &str, title: &str, snippet: &str| api::SearchHit {
            space: "sp_personal".into(),
            id: id.into(),
            path: "outlearn-reflections/ideas".into(),
            title: title.into(),
            snippet: snippet.into(),
        };
        rt.update(|s, _| {
            s.searched("py".into(), vec![hit("pg_3k9x2m7q", "Notes app", "")]);
            s.searched(
                "pym".into(),
                vec![
                    hit("pg_py000001", "Pymble early thoughts", "**Pymble**"),
                    hit(
                        "pg_or000003",
                        "Ideas",
                        "# Ideas\n\n- [ ] …the **Pymble** handover…",
                    ),
                ],
            );
        });
        let items = rt.state.palette_items();
        assert_eq!(labels(&rt.state), ["Pymble early thoughts", "Ideas"]);
        assert_eq!(
            items[1].detail,
            "Myles's notes · Outlearn reflections · …the Pymble handover…"
        );

        // Down then Return opens the highlighted row and closes the palette.
        rt.update(|s, _| {
            s.palette_key(&Key::Down);
            s.palette_key(&Key::Up);
            s.palette_run(None);
        });
        assert!(rt.state.palette.is_none());
        let page = |id: &str| Some(Place::Page("sp_personal".into(), id.into()));
        let home = Some(Place::Home("sp_personal".into()));
        assert_eq!(rt.state.here(), page("pg_py000001"));

        // Back and Forward retrace where the window went.
        rt.update(|s, _| s.go_back());
        assert_eq!(rt.state.here(), home);
        rt.update(|s, _| s.go_back());
        assert_eq!(rt.state.here(), page("pg_3k9x2m7q"));
        assert!(rt.state.back.is_empty());
        rt.update(|s, _| s.go_forward());
        assert_eq!(rt.state.here(), home);
        rt.update(|s, _| s.go_forward());
        assert_eq!(rt.state.here(), page("pg_py000001"));
        assert!(rt.state.ahead.is_empty());
        // Going somewhere new drops what was ahead.
        rt.update(|s, _| {
            s.go_back();
            show(s, "pg_or000002", "outlearn-reflections/a-year-of-ai");
        });
        assert!(rt.state.ahead.is_empty());

        // Moving the page shown: the top of its Space, or into any page but
        // the one it's in, itself and the To-dos page.
        rt.update(|s, _| s.open_palette(true));
        assert_eq!(
            labels(&rt.state),
            [
                "Top of Myles's notes",
                "Notes app",
                "Imported",
                "Ideas",
                "Pymble early thoughts",
                "Year 9 camp"
            ]
        );
        query(&mut rt, "pym");
        assert_eq!(labels(&rt.state), ["Pymble early thoughts"]);
        rt.update(|s, _| {
            s.close_palette();
            s.receive(Msg::Moved {
                space: "sp_personal".into(),
                from: "outlearn-reflections/a-year-of-ai".into(),
                notice: Some("Moved “Draft: a year of AI at Knox” to Pymble early thoughts".into()),
                result: Ok(Page {
                    id: "pg_or000002".into(),
                    path: "pymble-early-thoughts/a-year-of-ai".into(),
                    ..a_page()
                }),
            })
        });
        assert!(matches!(
            rt.state.undo.as_ref().map(|u| &u.action),
            Some(UndoAction::MoveBack { id, path, .. })
                if id == "pg_or000002" && path == "outlearn-reflections/a-year-of-ai"
        ));
        // An undone move offers no Undo of its own.
        rt.update(|s, _| {
            s.undo();
            s.receive(Msg::Moved {
                space: "sp_personal".into(),
                from: "pymble-early-thoughts/a-year-of-ai".into(),
                notice: None,
                result: Ok(a_page()),
            })
        });
        assert!(rt.state.undo.is_none());

        // Quick capture files to the topic shown, and keeps the field ready.
        rt.update(|s, _| {
            show(s, "pg_or000002", "outlearn-reflections/a-year-of-ai");
            s.open_capture();
            *s.capture_edit() = focused("  Buy   oat milk ");
            s.capture_submit();
        });
        rt.frame(1.0 / 60.0);
        let capture = rt.state.capture.as_ref().expect("capture");
        assert_eq!(
            capture.topic.as_ref().map(|t| t.2.as_str()),
            Some("Outlearn reflections")
        );
        assert_eq!(capture.added, ["Buy oat milk"]);
        assert!(capture.edit.text.is_empty());
        assert!(rt.find("capture-goes").is_some());
        // One that fails says so and leaves the list.
        rt.update(|s, _| {
            s.receive(Msg::TodoAdded(
                "Buy oat milk".into(),
                Err(api::Error::Other("Offline.".into())),
            ))
        });
        let capture = rt.state.capture.as_ref().expect("capture");
        assert!(capture.added.is_empty());
        assert!(
            capture
                .error
                .as_deref()
                .is_some_and(|e| e.starts_with("Couldn't add “Buy oat milk”"))
        );
        // On a Space's home it files to To-dos.
        rt.update(|s, _| {
            s.open_home("sp_personal");
            s.open_capture();
        });
        assert!(rt.state.capture.as_ref().is_some_and(|c| c.topic.is_none()));

        // Archiving the topic of the page shown leaves for its Space's home.
        rt.update(|s, _| {
            s.close_capture();
            show(s, "pg_or000002", "outlearn-reflections/a-year-of-ai");
            s.receive(Msg::Archived {
                space: "sp_personal".into(),
                id: "pg_or000001".into(),
                notice: "Archived “Outlearn reflections” with 2 pages".into(),
                result: Ok(a_page()),
            })
        });
        assert_eq!(rt.state.here(), home);
        assert!(rt.state.undo.is_some());

        // At launch the app reopens the page it showed last, once its Space's
        // pages say it's still there.
        let mut s = init();
        s.reopen = Some(Place::Page("sp_team".into(), "pg_zz99yy88".into()));
        s.receive(Msg::Pages("sp_personal".into(), Ok(Vec::new())));
        assert!(s.here().is_none() && s.reopen.is_some());
        let plans = PageSummary {
            id: "pg_zz99yy88".into(),
            ..Default::default()
        };
        s.receive(Msg::Pages("sp_team".into(), Ok(vec![plans])));
        assert_eq!(
            s.here(),
            Some(Place::Page("sp_team".into(), "pg_zz99yy88".into()))
        );
        let mut s = init();
        s.reopen = Some(Place::Page("sp_team".into(), "pg_gone0000".into()));
        s.receive(Msg::Pages("sp_team".into(), Ok(Vec::new())));
        assert!(s.here().is_none() && s.reopen.is_none());
    }

    #[test]
    fn formatting_floats_over_a_selection_and_the_title_shows_once() {
        let mut sample = state("owner");
        rich_sample(&mut sample);
        let mut rt = runtime_of(sample);
        // The page starts with its title as a heading: no separate title.
        assert!(rt.find("title").is_none());
        let first = run_keys(&rt.state)[0];
        tap(&mut rt, &format!("run/{first}"));
        assert!(
            rt.find("format-float").is_none(),
            "a caret alone shows no bar"
        );
        rt.update(|s, _| {
            let e = s.run_edit(first);
            let at = e.text.find("bold").expect("bold");
            e.set_selection(at, at + 4);
        });
        for _ in 0..3 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.find("format-float").is_some(), "a selection shows it");
        tap(&mut rt, "fmt/italic");
        let written = rt.state.run(first).expect("the run").written();
        assert!(
            written
                .iter()
                .any(|w| w.contains("Plain, bold") && w.contains("italic")),
            "{written:?}"
        );

        // A page that doesn't start with its title shows it, editable.
        let mut titled = state("owner");
        rich_sample(&mut titled);
        if let Some(Load::Ready(page)) = &mut titled.page {
            page.blocks.remove(0);
        }
        titled.segments.clear();
        titled.rebuild();
        let rt = runtime_of(titled);
        assert!(rt.find("title").is_some());
        assert_eq!(rt.state.title.text, "Notes app");
    }

    #[test]
    fn slash_table_shows_a_table_at_once_and_keeps_what_was_typed() {
        use rune::{Key, Mods};
        let mut sample = state("owner");
        rich_sample(&mut sample);
        let mut rt = runtime_of(sample);
        let first = run_keys(&rt.state)[0];
        tap(&mut rt, &format!("run/{first}"));
        rt.update(|s, _| s.run_edit(first).set_caret(usize::MAX));
        let press = |rt: &mut Runtime<State>, key: Key| {
            rt.key(KeyEvent {
                key,
                mods: Mods::default(),
            });
            rt.frame(1.0 / 60.0);
        };
        press(&mut rt, Key::Enter);
        for c in "/table".chars() {
            press(&mut rt, Key::Text(c.into()));
        }
        press(&mut rt, Key::Enter);
        // The run saves now, not after a pause, and a stand-in takes typing
        // from the very next key.
        assert!(matches!(rt.state.queued[..], [Queued::Table]));
        assert!(rt.find("table-due").is_some(), "a table shows at once");
        let run = rt.state.run(first).expect("the run");
        assert_eq!(run.changed, Some(NOW));
        for c in "Name".chars() {
            press(&mut rt, Key::Text(c.into()));
        }
        assert_eq!(
            rt.state.table_due.as_ref().map(|d| d.first.text.as_str()),
            Some("Name")
        );

        // The server's table lands: the typing moves into its first cell.
        rt.update(|s, _| {
            s.queued.clear();
            if let Some(Load::Ready(page)) = &mut s.page {
                page.blocks.push(
                    serde_json::from_value(serde_json::json!({"id": "t9t9", "rev": 1,
                        "type": "table", "rows": [[{"text": ""}, {"text": ""}], [{"text": ""}, {"text": ""}]]}))
                    .unwrap(),
                );
            }
            s.rebuild();
        });
        for _ in 0..3 {
            rt.frame(1.0 / 60.0);
        }
        assert!(rt.state.table_due.is_none());
        assert!(rt.find("table-due").is_none());
        let (_, value, _) = rt.state.due_table(100.0).expect("the typing saves");
        assert_eq!(value["rows"][0][0], serde_json::json!({"text": "Name"}));
    }

    /// The walk and its chat, in a window `width` points wide.
    fn desk_runtime(width: f32) -> Runtime<State> {
        let mut s = init();
        guillam::sample(&mut s, false);
        let env = Env {
            system_dark: false,
            scale: 2.0,
        };
        let mut rt = Runtime::new(s, view::view, (width, 800.0), env);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        rt
    }

    #[test]
    fn chat_and_the_page_share_the_window_and_keep_unsaved_words() {
        let mut rt = desk_runtime(1280.0);
        let first = format!("run/{}", run_keys(&rt.state)[0]);
        let (ask, page) = (rt.find("ask").unwrap(), rt.find(&first).unwrap());
        assert!(ask.0 < page.0, "chat is beside the page");

        let share = rt.state.desk.share;
        let (x, y) = rt.find("desk-handle").expect("the handle");
        rt.pointer_move(x, y);
        rt.pointer_down(x, y);
        for step in 1..=10 {
            rt.pointer_move(x + 6.0 * step as f32, y);
            rt.frame(1.0 / 60.0);
        }
        rt.pointer_up(x + 60.0, y);
        rt.frame(1.0 / 60.0);
        assert!(rt.state.desk.share > share, "{}", rt.state.desk.share);
        assert!(rt.find("ask").unwrap().0 > ask.0, "chat got wider");

        let key = run_keys(&rt.state)[0];
        rt.update(|s, _| s.run_edit(key).insert("Unsaved "));
        rt.frame(1.0 / 60.0);
        tap(&mut rt, "view/chat");
        assert!(rt.find("ask").is_some() && rt.find(&first).is_none());
        tap(&mut rt, "view/page");
        assert!(rt.find("ask").is_none() && rt.find(&first).is_some());
        tap(&mut rt, "view/both");
        assert!(rt.find("ask").is_some() && rt.find(&first).is_some());
        assert!(rt.state.run_edit(key).text.contains("Unsaved "));
    }

    #[test]
    fn a_narrow_window_shows_one_side_and_opening_a_page_brings_it_forward() {
        let mut rt = desk_runtime(660.0);
        assert!(rt.find("view/both").is_none());
        tap(&mut rt, "view/chat");
        assert!(rt.find("ask").is_some() && rt.find("meta").is_none());
        // A source opens in the chat's place.
        tap(&mut rt, "source/pack/pg_a1b2c3d4");
        rt.update(|s, tx| {
            poll(s, 1.0, tx);
        });
        rt.frame(1.0 / 60.0);
        assert!(rt.find("ask").is_none());
        let shown = rt.state.selected.as_ref().map(|(_, id)| id.as_str());
        assert_eq!(shown, Some("pg_a1b2c3d4"));

        // With room for both, a page opened from chat alone goes beside it.
        let mut rt = desk_runtime(1280.0);
        tap(&mut rt, "view/chat");
        tap(&mut rt, "page/sp_personal/pg_a1b2c3d4");
        assert!(rt.state.desk.both && rt.find("ask").is_some());
    }

    #[test]
    fn a_viewer_gets_no_editors_or_formatting() {
        let mut rt = runtime("viewer");
        tap(&mut rt, "block/b2e4");
        assert!(rt.state.editing.is_none());
        assert!(rt.find("format").is_none());
    }

    #[test]
    fn notes_nesting_ticks_and_links_work_by_key_and_click() {
        use rune::Mods;
        let mut state = state("owner");
        todos_sample(&mut state);
        let mut rt = runtime_of(state);
        let key = run_keys(&rt.state)[0];
        let field = format!("run/{key}");
        let press = |rt: &mut Runtime<State>, key: Key, mods: Mods| {
            rt.key(KeyEvent { key, mods });
            rt.frame(1.0 / 60.0);
        };
        let none = Mods::default();
        let shift = Mods {
            shift: true,
            ..none
        };
        let block = |rt: &Runtime<State>, i: usize| -> serde_json::Value {
            serde_json::from_str(&rt.state.run(key).unwrap().written()[i]).unwrap()
        };

        // A click on an address opens it; on a link too.
        for url in ["https://lnkd.example/p/guk4iWrM", "https://trailer.example"] {
            let at = rt.find(&format!("auto:{url}")).or(rt.find(url));
            let (x, y) = at.unwrap_or_else(|| panic!("no link to {url}"));
            rt.pointer_down(x, y);
            rt.pointer_up(x, y);
            rt.frame(1.0 / 60.0);
            assert_eq!(rt.take_url_requests(), [url]);
        }

        // Shift-Return starts a to-do's notes; Return there adds a line.
        tap(&mut rt, &field);
        let e = rt.state.run_edit(key);
        e.set_caret(e.text.find("podcast").unwrap() + "podcast".len());
        press(&mut rt, Key::Enter, shift);
        for c in ["a", "b"] {
            press(&mut rt, Key::Text(c.into()), none);
        }
        press(&mut rt, Key::Enter, none);
        press(&mut rt, Key::Text("c".into()), none);
        assert_eq!(block(&rt, 1)["notes"]["text"], "ab\nc");
        // Return twice leaves them for a to-do, first of those under it.
        press(&mut rt, Key::Enter, none);
        press(&mut rt, Key::Enter, none);
        press(&mut rt, Key::Text("new".into()), none);
        let new = serde_json::json!({"type": "todo", "level": 1, "text": "new"});
        assert_eq!(block(&rt, 2), new);
        // Shift-Tab moves it out, with what follows under it.
        press(&mut rt, Key::Tab, shift);
        assert_eq!(block(&rt, 2)["level"], serde_json::Value::Null);
        // There's no room to move it back: what it took under it is three deep.
        press(&mut rt, Key::Tab, none);
        assert_eq!(block(&rt, 2)["level"], serde_json::Value::Null);
        let cmd = Mods { cmd: true, ..none };
        press(&mut rt, Key::Command('z'), cmd);
        assert_eq!(block(&rt, 2), new);

        // Deleting the parent's line moves up what was under it, in one undo.
        let e = rt.state.run_edit(key);
        let before = doc::written(e);
        let start = e.text.find("\u{2610}Start").unwrap();
        let end = start + e.text[start..].find("\nab").unwrap() + 6;
        e.set_selection(start, end);
        press(&mut rt, Key::Backspace, none);
        assert_eq!(block(&rt, 1)["level"], serde_json::Value::Null);
        press(&mut rt, Key::Command('z'), cmd);
        assert_eq!(rt.state.run(key).unwrap().written(), before);

        // Ticking a parent offers Undo for what it ticked under it.
        let id = rt.state.run(key).unwrap().edit.pills().next().unwrap();
        let id = id.1.to_string();
        rt.update(|s, _| {
            s.pill_pressed(key, &id, 1.0);
        });
        rt.frame(1.0 / 60.0);
        let ticked = |rt: &Runtime<State>| {
            let all = rt.state.run(key).unwrap().written();
            all.iter()
                .filter(|w| w.contains("\"checked\":true"))
                .count()
        };
        assert_eq!(ticked(&rt), 6);
        let notice = rt.state.undo.as_ref().map(|u| u.notice.clone());
        assert_eq!(notice.as_deref(), Some("Ticked with 4 to-dos under it"));
        rt.frame(1.0);
        tap(&mut rt, "undo-button");
        assert_eq!(ticked(&rt), 1);
        // The button took the keys; the format bar shows with the editor's.
        tap(&mut rt, &field);

        // Link: an address, or a page by name.
        for (typed, mark) in [
            (
                "a.example/b",
                serde_json::json!({"type": "link", "url": "https://a.example/b"}),
            ),
            (
                "wel",
                serde_json::json!({"type": "page", "page": "pg_00000000"}),
            ),
        ] {
            let at = rt.state.run_edit(key).text.find("Name").unwrap();
            rt.update(|s, _| s.run_edit(key).set_selection(at, at + 4));
            for _ in 0..3 {
                rt.frame(1.0 / 60.0);
            }
            tap(&mut rt, "fmt/link");
            for c in typed.chars() {
                press(&mut rt, Key::Text(c.into()), none);
            }
            press(&mut rt, Key::Enter, none);
            let all = rt.state.run(key).unwrap().written();
            let named = all.iter().find(|w| w.contains("Name it")).unwrap();
            let named: serde_json::Value = serde_json::from_str(named).unwrap();
            for (k, v) in mark.as_object().unwrap() {
                assert_eq!(&named["marks"][0][k], v, "{named}");
            }
            let e = rt.state.run_edit(key);
            e.set_selection(at, at + 4);
            e.set_link(None);
        }
    }
}

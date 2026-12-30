//! Notes for iPhone: a To-dos list that's ready to type into, an assistant to
//! ask, and your pages to read.
//!
//! To-dos live in a file on the phone, so adding one needs no connection and
//! no sign-in. Once signed in, [`sync`] sends what changed here and brings back
//! the to-dos on every page, which is where the server keeps them. The Spaces
//! and page lists are kept in the same file, so the topic picker works offline
//! too. So are requests to the assistant, which go once there's a connection.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use rune::{
    App, AppSpec, Color, Cx, El, Haptic, Icon, Image, ImageCache, ImpactStrength,
    KeyboardDismissMode, ScrollSpec, TextEdit, TextStyle, Tx, Waker, col, el, row, text,
};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Dialog, DialogMetrics, Kit, Markdown, MarkdownStyle,
    NavigationPage, NavigationStack, NavigationStackState, PaletteFocus, PaletteSeed, Radius,
    TextArea, TextInput, glyphs,
};
use serde::{Deserialize, Serialize};

use crate::api::{self, Api, Page, PageSummary, SignIn, Space, Turn};
use crate::{Load, doc};

/// The scheme is the bundle ID; `bundle-ios.sh` registers it.
const REDIRECT: &str = "education.outlearn.notes:/callback";
const MARGIN: f32 = 16.0;
/// With its top line, 49 pt as UIKit's is; the icon and label sit where its do.
const TAB_BAR: f32 = 48.0;
/// The corner of a card.
const CARD: f32 = 12.0;
/// How long after a sync fails to try again, while the app is open.
const RETRY: Duration = Duration::from_secs(20);

/// The page a to-do belongs on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Topic {
    space: String,
    page: String,
    title: String,
}

/// The page the server keeps a to-do on.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Place {
    space: String,
    page: String,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
struct Todo {
    /// Made here for a new one, so the server can tell a resend from a second
    /// to-do.
    id: String,
    text: String,
    /// `None` on the personal Space's To-dos page.
    topic: Option<Topic>,
    done: bool,
    /// `None` until the server has it.
    #[serde(default)]
    at: Option<Place>,
    /// Whether it's ticked on the server.
    #[serde(default)]
    checked: bool,
    /// Ticked or unticked here, and the server hasn't answered for it as it is
    /// now. `done` and `checked` can't tell when it's put back while the first
    /// change is on its way.
    #[serde(default)]
    changed: bool,
    /// Ticked since the list was opened, so still shown, struck through.
    #[serde(skip)]
    lingers: bool,
}

impl Todo {
    /// Changed here since the server last heard.
    fn waiting(&self) -> bool {
        self.at.is_none() || self.changed || self.done != self.checked
    }

    /// Tells it from every other: the server's IDs are unique only on a page.
    fn key(&self) -> String {
        match &self.at {
            Some(at) => format!("{}/{}", at.page, self.id),
            None => self.id.clone(),
        }
    }

    /// The same to-do on the server. A page kept as Markdown numbers the to-dos
    /// in a block, so one sent as `abc` comes back as `abc.0`.
    fn is(&self, place: &Place, id: &str) -> bool {
        self.at.as_ref() == Some(place)
            && (self.id == id || id.strip_suffix(".0") == Some(self.id.as_str()))
    }
}

/// A to-do ticked or unticked on a page: the `n`th of the page's `count`.
#[derive(Clone)]
struct PageTick {
    space: String,
    page: String,
    n: usize,
    count: usize,
    on: bool,
}

/// A page's Markdown with the ticks still on their way in place, and where its
/// to-dos are in it.
fn ticked(page: &Page, ticks: &[PageTick]) -> (String, Vec<usize>) {
    let mut source = doc::markdown_below_title(page);
    let tasks = doc::tasks(&source);
    for tick in ticks {
        if tick.page == page.id && tick.count == tasks.len() {
            let at = tasks[tick.n] + 1;
            source.replace_range(at..at + 1, if tick.on { "x" } else { " " });
        }
    }
    (source, tasks)
}

/// What a sync did, for [`merge`] to apply to the to-dos as they are by then.
#[derive(Default)]
struct Synced {
    /// The to-dos the server took, by the ID made here.
    added: Vec<(String, Place)>,
    /// The ticks it took or turned down, by key: either way its list is right.
    settled: Vec<(String, bool)>,
    /// Every to-do on the server, if it could be read.
    list: Option<Vec<Todo>>,
    error: Option<api::Error>,
}

/// Sends the to-dos added and ticked here, then reads the server's list.
fn sync(api: &Api, mut todos: Vec<Todo>) -> Synced {
    let mut out = Synced::default();
    if let Err(e) = send(api, &mut todos, &mut out) {
        out.error = Some(e);
    }
    out
}

fn send(api: &Api, todos: &mut [Todo], out: &mut Synced) -> Result<(), api::Error> {
    for todo in todos.iter_mut().filter(|t| t.at.is_none()) {
        let page = todo.topic.as_ref().map(|t| (&*t.space, &*t.page));
        let added = match api.add_todo(&todo.id, &todo.text, page) {
            // Its page is gone or closed to this person: the To-dos page
            // takes it.
            Err(api::Error::Refused(_)) if page.is_some() => {
                api.add_todo(&todo.id, &todo.text, None)
            }
            result => result,
        };
        match added {
            Ok(added) => {
                let place = Place {
                    space: added.space,
                    page: added.page.id,
                };
                out.added.push((todo.id.clone(), place.clone()));
                todo.at = Some(place);
            }
            // It stays on the phone; the others still go.
            Err(e @ api::Error::Refused(_)) => out.error = Some(e),
            Err(e) => return Err(e),
        }
    }
    let mut list = server_todos(api.todos()?);
    for todo in todos.iter().filter(|t| t.at.is_some() && t.waiting()) {
        // One that's gone, or says something else now, is left as it is there.
        if let Some(there) = list.iter_mut().find(|t| {
            let at = t.at.as_ref().expect("the server's have a place");
            todo.is(at, &t.id) && t.text == todo.text
        }) && there.checked != todo.done
        {
            let at = there.at.as_ref().expect("the server's have a place");
            match api.set_todo(&at.space, &at.page, &there.id, todo.done, &there.text) {
                Ok(()) => {
                    there.checked = todo.done;
                    there.done = todo.done;
                }
                Err(api::Error::Conflict(_)) => {}
                Err(e @ api::Error::Refused(_)) => out.error = Some(e),
                Err(e) => {
                    out.list = Some(list);
                    return Err(e);
                }
            }
        }
        out.settled.push((todo.key(), todo.done));
    }
    out.list = Some(list);
    Ok(())
}

/// Whether a page is where to-dos without a topic go.
fn is_inbox(kind: &str, path: &str) -> bool {
    kind == "personal" && path == "to-dos"
}

fn server_todos(spaces: Vec<api::SpaceTodos>) -> Vec<Todo> {
    let mut todos = Vec::new();
    for api::SpaceTodos { space, pages } in spaces {
        for page in pages {
            let topic = (!is_inbox(&space.kind, &page.path)).then(|| Topic {
                space: space.id.clone(),
                page: page.id.clone(),
                title: page.title,
            });
            todos.extend(page.todos.into_iter().map(|t| Todo {
                id: t.id,
                text: t.text,
                topic: topic.clone(),
                done: t.checked,
                at: Some(Place {
                    space: space.id.clone(),
                    page: page.id.clone(),
                }),
                checked: t.checked,
                changed: false,
                lingers: false,
            }));
        }
    }
    todos
}

/// Brings the to-dos up to date with a sync, keeping what was added or ticked
/// here while it ran.
fn merge(todos: &mut Vec<Todo>, synced: Synced) {
    for (id, place) in synced.added {
        if let Some(todo) = todos.iter_mut().find(|t| t.at.is_none() && t.id == id) {
            todo.at = Some(place);
        }
    }
    let Some(list) = synced.list else {
        return;
    };
    let mut merged = Vec::new();
    for mut there in list {
        let at = there.at.as_ref().expect("the server's have a place");
        if let Some(here) = todos.iter().find(|t| t.is(at, &there.id)) {
            let settled = synced.settled.contains(&(here.key(), here.done));
            if here.waiting() && !settled {
                there.done = here.done;
                there.changed = true;
            }
            there.lingers = here.lingers && there.done;
        }
        if !there.done || there.lingers || there.waiting() {
            merged.push(there);
        }
    }
    merged.extend(todos.drain(..).filter(|t| t.at.is_none()));
    *todos = merged;
}

/// A request to the assistant.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Ask {
    /// Made here, so the server can tell a resend from a second request.
    id: String,
    text: String,
    /// `None` until the server has answered.
    turn: Option<Turn>,
    /// Why the server wouldn't take it, or undo it.
    error: Option<String>,
}

impl Ask {
    /// Still to be sent or answered.
    fn waiting(&self) -> bool {
        match &self.turn {
            None => self.error.is_none(),
            Some(turn) => turn.status == "running" && self.error.is_none(),
        }
    }
}

/// How many answered requests the phone keeps.
const ASKS_KEPT: usize = 20;

#[derive(Clone, Serialize, Deserialize)]
struct SpacePages {
    space: Space,
    pages: Vec<PageSummary>,
}

/// What the phone keeps.
#[derive(Default, Serialize, Deserialize)]
struct Store {
    todos: Vec<Todo>,
    spaces: Vec<SpacePages>,
    /// Oldest first.
    #[serde(default)]
    asks: Vec<Ask>,
}

impl Store {
    fn path() -> Option<PathBuf> {
        let home = PathBuf::from(std::env::var_os("HOME")?);
        Some(home.join("Library/Application Support/education.outlearn.notes/phone.json"))
    }

    fn load(path: &PathBuf) -> Result<Store, String> {
        match std::fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Store::default()),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Replaces the file whole, so a crash can't leave half of it.
    fn save(&self, path: &PathBuf) -> std::io::Result<()> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let next = path.with_extension("next");
        std::fs::write(&next, serde_json::to_vec(self)?)?;
        std::fs::rename(next, path)
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Tab {
    Todos,
    Ask,
    Pages,
}

#[derive(Clone, Debug, PartialEq)]
enum Screen {
    Todos,
    Topics,
    Pages,
    Page { space: String, page: String },
}

enum Session {
    /// Looking for a saved session.
    Starting,
    SignedOut,
    /// Waiting for the browser: `None` until there's a page for it to open.
    SigningIn(Option<Arc<SignIn>>),
    /// The browser has answered; swapping its code for a session.
    Finishing,
    SignedIn(Arc<Api>),
}

enum Msg {
    /// The saved session, or else the sign-in the browser hasn't answered.
    Restored(Option<Arc<Api>>, Option<Arc<SignIn>>),
    SignInReady(Result<Arc<SignIn>, String>),
    SignedIn(Result<Arc<Api>, String>),
    Spaces(Result<Vec<SpacePages>, api::Error>),
    /// A finished sync, and the session it was for.
    Synced(Arc<Api>, Synced),
    /// Time to try sending the to-dos again.
    Retry,
    Page(String, Result<Page, api::Error>),
    /// A tick on a page, by its ID, and the page as it is after.
    Ticked(String, Result<(), api::Error>, Result<Page, api::Error>),
    /// The answer to a request, by its ID, and the session it was for.
    Answered(Arc<Api>, String, Result<Turn, api::Error>),
    /// A request with its changes taken back.
    Undone(String, Result<Turn, api::Error>),
    /// An image's bytes, by its source as written (`att:<id>`).
    Image(String, Vec<u8>),
}

struct State {
    session: Session,
    server: TextEdit,
    store: Store,
    /// Where the store is kept; `None` in headless runs and when the file
    /// there couldn't be read, so it's never overwritten.
    path: Option<PathBuf>,
    tab: Tab,
    todos: NavigationStackState<Screen>,
    pages: NavigationStackState<Screen>,
    draft: TextEdit,
    topic: Option<Topic>,
    syncing: bool,
    /// Something changed during the sync, so another follows it.
    sync_again: bool,
    /// A [`Msg::Retry`] is on its way.
    retrying: bool,
    /// Why the last sync didn't finish.
    sync_error: Option<String>,
    ask: TextEdit,
    /// A request is with the server.
    asking: bool,
    /// Why the last request didn't reach the server; it'll be sent again.
    ask_error: Option<String>,
    /// The request being undone, by ID.
    undoing: Option<String>,
    /// The pages opened, by ID, kept to show again while they reload.
    opened: HashMap<String, Load<Page>>,
    /// The ticks made on pages that the server hasn't answered, in order: the
    /// first is being sent.
    ticks: Vec<PageTick>,
    /// The images of pages opened, by source as written.
    images: HashMap<String, Image>,
    cache: Option<ImageCache>,
    /// How many images are still decoding.
    decoding: usize,
    /// Why the to-dos couldn't be read or saved.
    error: Option<String>,
    /// Why the pages couldn't load, or signing in failed. Shown with the pages
    /// only: the to-dos work without a connection.
    pages_error: Option<String>,
    /// The browser has a sign-in to open.
    open: Option<String>,
    /// The browser's answer, when it's what launched the app: it waits for
    /// the sign-in it answers to be read.
    answer: Option<String>,
    /// Whether to-dos may be typed as soon as the list shows: at launch.
    ready: bool,
    /// Asking whether to sign out.
    leaving: bool,
    send: Sender<Msg>,
    receive: Receiver<Msg>,
    waker: Option<Waker>,
}

fn init() -> State {
    let server = std::env::var("NOTES_SERVER")
        .ok()
        .or(option_env!("NOTES_PUBLIC_URL").map(String::from))
        .unwrap_or_default();
    let (send, receive) = channel();
    State {
        session: Session::Starting,
        server: TextEdit::new(server),
        store: Store::default(),
        path: None,
        tab: Tab::Todos,
        todos: NavigationStackState::new(Screen::Todos),
        pages: NavigationStackState::new(Screen::Pages),
        draft: TextEdit::default(),
        topic: None,
        syncing: false,
        sync_again: false,
        retrying: false,
        sync_error: None,
        ask: TextEdit::default(),
        asking: false,
        ask_error: None,
        undoing: None,
        opened: HashMap::new(),
        ticks: Vec::new(),
        images: HashMap::new(),
        cache: None,
        decoding: 0,
        error: None,
        pages_error: None,
        open: None,
        answer: None,
        ready: true,
        leaving: false,
        send,
        receive,
        waker: None,
    }
}

impl State {
    /// Runs `work` off the UI thread; its message lands in `poll`.
    fn spawn(&self, work: impl FnOnce() -> Msg + Send + 'static) {
        let (send, waker) = (self.send.clone(), self.waker.clone());
        rune::task::spawn("notes-phone", move || {
            send.send(work()).ok();
            if let Some(wake) = waker {
                wake();
            }
        })
        .ok();
    }

    fn save(&mut self) -> bool {
        let Some(path) = &self.path else {
            return rune::is_headless();
        };
        match self.store.save(path) {
            Ok(()) => {
                self.error = None;
                true
            }
            Err(e) => {
                self.error = Some(format!("Couldn't save on this phone: {e}"));
                false
            }
        }
    }

    /// Adds what's typed, and returns the new to-do's key. It stays in the
    /// field if it couldn't be saved.
    fn add(&mut self) -> Option<String> {
        // As the server keeps it, so ticking can say what it expects there.
        let text = self.draft.text.split_whitespace().collect::<Vec<_>>();
        let text = text.join(" ");
        if text.is_empty() {
            return None;
        }
        self.store.todos.push(Todo {
            id: api::todo_id(),
            text,
            topic: self.topic.clone(),
            ..Todo::default()
        });
        if self.save() {
            self.sync();
            self.draft = TextEdit::default();
            self.draft.focused = true;
            self.store.todos.last().map(Todo::key)
        } else {
            self.store.todos.pop();
            None
        }
    }

    fn toggle(&mut self, key: &str) {
        let Some(i) = self.store.todos.iter().position(|t| t.key() == key) else {
            return;
        };
        let before = self.store.todos[i].clone();
        let todo = &mut self.store.todos[i];
        todo.done = !todo.done;
        todo.changed = true;
        todo.lingers = todo.done;
        if self.save() {
            self.sync();
        } else {
            self.store.todos[i] = before;
        }
    }

    /// Clears the ticked to-dos away, now that the list has been left.
    fn tidy(&mut self) {
        for todo in &mut self.store.todos {
            todo.lingers = false;
        }
        self.store.todos.retain(|t| !t.done || t.waiting());
    }

    /// Sends the to-dos changed here and reads the server's, off the UI
    /// thread, one sync at a time.
    fn sync(&mut self) {
        let Session::SignedIn(api) = &self.session else {
            return;
        };
        // A to-do goes only once it's safe on the phone with its ID.
        if self.path.is_none() || self.error.is_some() {
            return;
        }
        if self.syncing {
            self.sync_again = true;
            return;
        }
        self.syncing = true;
        let (api, todos) = (api.clone(), self.store.todos.clone());
        self.spawn(move || {
            let synced = sync(&api, todos);
            Msg::Synced(api, synced)
        });
    }

    fn synced(&mut self, api: &Arc<Api>, synced: Synced) {
        self.syncing = false;
        let again = std::mem::take(&mut self.sync_again);
        // Signed out meanwhile, or in as someone else: not their list.
        if !matches!(&self.session, Session::SignedIn(now) if Arc::ptr_eq(now, api)) {
            self.sync();
            return;
        }
        self.sync_error = synced.error.as_ref().map(ToString::to_string);
        let signed_out = synced.error == Some(api::Error::SignedOut);
        // What the server refused once it would refuse again.
        let retry = !matches!(synced.error, None | Some(api::Error::Refused(_)));
        merge(&mut self.store.todos, synced);
        self.save();
        if signed_out {
            self.failed(api::Error::SignedOut);
        } else if again {
            self.sync();
        } else if retry {
            self.retry();
        }
    }

    /// Tries what hasn't reached the server again in a while.
    fn retry(&mut self) {
        if !self.retrying {
            self.retrying = true;
            self.spawn(|| {
                std::thread::sleep(RETRY);
                Msg::Retry
            });
        }
    }

    /// Asks the assistant what's typed. It stays in the field if it couldn't
    /// be saved.
    fn ask(&mut self) {
        let text = self.ask.text.trim().to_owned();
        if text.is_empty() {
            return;
        }
        let before = self.store.asks.clone();
        self.store.asks.push(Ask {
            id: api::todo_id(),
            text,
            turn: None,
            error: None,
        });
        let asks = &mut self.store.asks;
        while asks.len() > ASKS_KEPT
            && let Some(old) = asks.iter().position(|a| !a.waiting())
        {
            asks.remove(old);
        }
        if self.save() {
            self.ask = TextEdit::default();
            self.send_ask();
        } else {
            self.store.asks = before;
        }
    }

    /// Sends the first request waiting, or asks how it went if the server has
    /// it, one at a time.
    fn send_ask(&mut self) {
        let Session::SignedIn(api) = &self.session else {
            return;
        };
        if self.asking || self.path.is_none() {
            return;
        }
        let Some(ask) = self.store.asks.iter().find(|a| a.waiting()).cloned() else {
            return;
        };
        self.asking = true;
        let api = api.clone();
        self.spawn(move || {
            let result = match ask.turn {
                None => api.ask(&ask.id, &ask.text),
                Some(_) => api.turn(&ask.id),
            };
            Msg::Answered(api, ask.id, result)
        });
    }

    fn answered_ask(&mut self, api: &Arc<Api>, id: &str, result: Result<Turn, api::Error>) {
        self.asking = false;
        // Signed out meanwhile, or in as someone else: not their answer.
        if !matches!(&self.session, Session::SignedIn(now) if Arc::ptr_eq(now, api)) {
            self.send_ask();
            return;
        }
        self.ask_error = None;
        let ask = self.store.asks.iter_mut().find(|a| a.id == id);
        match result {
            Ok(turn) => {
                let changed = turn.status != "running" && !turn.changes.is_empty();
                if let Some(ask) = ask {
                    ask.turn = Some(turn);
                }
                self.save();
                if changed {
                    self.changed_there();
                }
            }
            Err(error @ (api::Error::Refused(_) | api::Error::Conflict(_))) => {
                if let Some(ask) = ask {
                    ask.error = Some(error.to_string());
                }
                self.save();
            }
            Err(api::Error::SignedOut) => return self.failed(api::Error::SignedOut),
            Err(error) => {
                self.ask_error = Some(error.to_string());
                return self.retry();
            }
        }
        self.send_ask();
    }

    /// Takes back what a request changed.
    fn undo(&mut self, id: String) {
        let Session::SignedIn(api) = &self.session else {
            return;
        };
        if self.undoing.is_some() {
            return;
        }
        let api = api.clone();
        self.undoing = Some(id.clone());
        self.spawn(move || {
            let result = api.undo(&id);
            Msg::Undone(id, result)
        });
    }

    /// Reads the to-dos and pages again after the assistant changed some.
    fn changed_there(&mut self) {
        self.sync();
        self.refresh();
    }

    fn show(&mut self, tab: Tab) {
        if self.tab != tab {
            self.tab = tab;
            self.tidy();
        }
        if tab == Tab::Todos {
            self.sync();
        }
        if tab == Tab::Pages {
            self.refresh();
        }
    }

    fn sign_in(&mut self) {
        let server = match api::normalize_server(&self.server.text) {
            Ok(server) => server,
            Err(error) => {
                // The address is typed there.
                self.show(Tab::Pages);
                self.pages_error = Some(error);
                return;
            }
        };
        self.pages_error = None;
        self.session = Session::SigningIn(None);
        self.spawn(move || {
            Msg::SignInReady(
                SignIn::begin(&server, "Outlearn Notes for iPhone", REDIRECT)
                    .inspect(SignIn::keep)
                    .map(Arc::new)
                    .map_err(|e| e.to_string()),
            )
        });
    }

    /// Opens the sign-in page again, for when its tab has gone.
    fn reopen_browser(&mut self) {
        if let Session::SigningIn(Some(sign_in)) = &self.session {
            self.open = Some(sign_in.authorize.clone());
            if let Some(wake) = &self.waker {
                wake();
            }
        }
    }

    fn cancel_sign_in(&mut self) {
        self.session = Session::SignedOut;
        rune::task::spawn("notes-forget", SignIn::forget).ok();
    }

    /// Takes the browser's answer to a sign-in.
    fn answered(&mut self, url: &str) {
        let sign_in = match &self.session {
            Session::Starting => {
                self.answer = Some(url.to_owned());
                return;
            }
            Session::SigningIn(Some(sign_in)) => sign_in.clone(),
            Session::SignedOut => {
                self.pages_error = Some("That sign-in is no longer under way. Try again.".into());
                return;
            }
            _ => return,
        };
        match sign_in.code(url) {
            None => {}
            Some(Ok(code)) => {
                self.session = Session::Finishing;
                self.spawn(move || {
                    let result = sign_in.finish(&code);
                    SignIn::forget();
                    Msg::SignedIn(result.map(Arc::new).map_err(|e| e.to_string()))
                });
            }
            Some(Err(error)) => {
                self.cancel_sign_in();
                self.pages_error = Some(error.to_string());
            }
        }
    }

    /// Forgets the session and what it could read, not the to-dos the server
    /// hasn't got.
    fn sign_out(&mut self) {
        self.spawn(|| {
            Api::sign_out();
            Msg::Restored(None, None)
        });
        self.session = Session::SignedOut;
        self.store.spaces.clear();
        self.store.todos.retain(|t| t.at.is_none());
        self.store.asks.retain(|a| a.turn.is_none());
        self.sync_error = None;
        self.ask_error = None;
        self.opened.clear();
        self.images.clear();
        self.ticks.clear();
        self.topic = None;
        self.save();
    }

    /// Loads the Spaces and their pages again, keeping the last ones shown.
    fn refresh(&self) {
        if let Session::SignedIn(api) = &self.session {
            let api = api.clone();
            self.spawn(move || {
                Msg::Spaces(api.spaces().and_then(|spaces| {
                    spaces
                        .into_iter()
                        .map(|space| {
                            let pages = api.pages(&space.id)?;
                            Ok(SpacePages { space, pages })
                        })
                        .collect()
                }))
            });
        }
    }

    fn open_page(&mut self, space: String, page: String, tx: &mut Tx) {
        let Session::SignedIn(api) = &self.session else {
            return;
        };
        if !matches!(self.opened.get(&page), Some(Load::Ready(_))) {
            self.opened.insert(page.clone(), Load::Loading);
        }
        let (api, sp, pg) = (api.clone(), space.clone(), page.clone());
        self.spawn(move || {
            let result = api.page(&sp, &pg);
            Msg::Page(pg, result)
        });
        NavigationStack::push(&mut self.pages, Screen::Page { space, page }, tx);
    }

    /// Opens a page from the to-do list, on the Pages tab.
    fn show_page(&mut self, space: String, page: String, tx: &mut Tx) {
        if !matches!(self.session, Session::SignedIn(_)) {
            return;
        }
        self.show(Tab::Pages);
        self.pages = NavigationStackState::new(Screen::Pages);
        self.open_page(space, page, tx);
    }

    /// Ticks or unticks a to-do on a page. It shows at once, and goes after
    /// the ones before it.
    fn tick_on_page(&mut self, tick: PageTick) {
        self.pages_error = None;
        self.ticks.push(tick);
        if self.ticks.len() == 1 {
            self.send_tick();
        }
    }

    /// Sends the first tick waiting, and reads its page again after.
    fn send_tick(&mut self) {
        let Session::SignedIn(api) = &self.session else {
            self.ticks.clear();
            return;
        };
        let Some(tick) = self.ticks.first().cloned() else {
            return;
        };
        let api = api.clone();
        self.spawn(move || {
            let PageTick {
                space,
                page,
                n,
                count,
                on,
            } = tick;
            let ticked = api.set_nth_todo(&space, &page, n, count, on);
            let now = api.page(&space, &page);
            Msg::Ticked(page, ticked, now)
        });
    }

    fn failed(&mut self, error: api::Error) {
        if error == api::Error::SignedOut {
            self.session = Session::SignedOut;
        }
        self.pages_error = Some(error.to_string());
    }

    fn receive(&mut self, msg: Msg) {
        match msg {
            Msg::Restored(Some(api), _) | Msg::SignedIn(Ok(api)) => {
                self.session = Session::SignedIn(api);
                self.pages_error = None;
                self.refresh();
                self.sync();
                self.send_ask();
            }
            Msg::Synced(api, synced) => self.synced(&api, synced),
            Msg::Retry => {
                self.retrying = false;
                self.sync();
                self.send_ask();
            }
            Msg::Answered(api, id, result) => self.answered_ask(&api, &id, result),
            Msg::Undone(id, result) => {
                self.undoing = None;
                let signed_out = result == Err(api::Error::SignedOut);
                if let Some(ask) = self.store.asks.iter_mut().find(|a| a.id == id) {
                    match result {
                        Ok(turn) => (ask.turn, ask.error) = (Some(turn), None),
                        Err(error) => ask.error = Some(error.to_string()),
                    }
                }
                self.save();
                if signed_out {
                    self.failed(api::Error::SignedOut);
                }
                self.changed_there();
            }
            Msg::Restored(None, sign_in) => {
                if matches!(self.session, Session::Starting) {
                    self.session = match sign_in {
                        Some(sign_in) => Session::SigningIn(Some(sign_in)),
                        None => Session::SignedOut,
                    };
                }
                if let Some(url) = self.answer.take() {
                    self.answered(&url);
                }
            }
            Msg::SignInReady(result) => {
                // Cancelled meanwhile: leave the browser closed.
                if !matches!(self.session, Session::SigningIn(_)) {
                    return;
                }
                match result {
                    Ok(sign_in) => {
                        self.open = Some(sign_in.authorize.clone());
                        self.session = Session::SigningIn(Some(sign_in));
                    }
                    Err(error) => {
                        self.session = Session::SignedOut;
                        self.pages_error = Some(error);
                    }
                }
            }
            Msg::SignedIn(Err(error)) => {
                self.session = Session::SignedOut;
                self.pages_error = Some(error);
            }
            Msg::Spaces(Ok(spaces)) => {
                self.pages_error = None;
                self.store.spaces = spaces;
                self.save();
            }
            Msg::Spaces(Err(error)) => self.failed(error),
            Msg::Page(id, Ok(page)) => {
                self.load_images(&page);
                self.opened.insert(id, Load::Ready(page));
            }
            Msg::Page(id, Err(error)) => {
                // The page as last read is better than an error in its place.
                if !matches!(self.opened.get(&id), Some(Load::Ready(_))) {
                    self.opened.insert(id, Load::Failed(error.to_string()));
                }
                self.failed(error);
            }
            Msg::Ticked(id, ticked, page) => {
                if !self.ticks.is_empty() {
                    self.ticks.remove(0);
                }
                match ticked {
                    Ok(()) => self.sync(),
                    Err(error) => {
                        // The rest on that page were made on top of this one.
                        self.ticks.retain(|t| t.page != id);
                        self.failed(error);
                    }
                }
                if let Ok(page) = page {
                    self.opened.insert(id, Load::Ready(page));
                }
                self.send_tick();
            }
            Msg::Image(src, bytes) => {
                if let Some(cache) = &self.cache {
                    self.images.insert(src, cache.load(bytes));
                }
            }
        }
    }

    /// Downloads a page's images, each shown as it arrives; one that fails
    /// shows its caption.
    fn load_images(&self, page: &Page) {
        let (Session::SignedIn(api), Screen::Page { space, .. }) =
            (&self.session, self.pages.top())
        else {
            return;
        };
        for src in doc::images(page) {
            if self.images.contains_key(&src) {
                continue;
            }
            let (api, space, send, waker) = (
                api.clone(),
                space.clone(),
                self.send.clone(),
                self.waker.clone(),
            );
            rune::task::spawn("notes-image", move || {
                let id = src.trim_start_matches("att:");
                if let Ok(bytes) = api.attachment(&space, id) {
                    send.send(Msg::Image(src, bytes)).ok();
                    if let Some(wake) = waker {
                        wake();
                    }
                }
            })
            .ok();
        }
    }

    /// A Team Space's name, for a to-do's heading. The personal Space goes
    /// without saying.
    fn team_name(&self, id: &str) -> Option<&str> {
        let found = self.store.spaces.iter().find(|s| s.space.id == id)?;
        (found.space.kind != "personal").then_some(&*found.space.name)
    }
}

fn setup(s: &mut State, waker: Waker) {
    s.cache = Some(ImageCache::new(waker.clone()));
    s.waker = Some(waker);
    // Headless runs (snapshots, scenes) stay off the disk, network and Keychain.
    if rune::is_headless() {
        return;
    }
    if let Some(path) = Store::path() {
        match Store::load(&path) {
            Ok(store) => {
                s.store = store;
                s.path = Some(path);
                // Build 2's IDs aren't ones the server takes.
                for todo in &mut s.store.todos {
                    if todo.at.is_none() && todo.id.len() != 12 {
                        todo.id = api::todo_id();
                    }
                }
                s.save();
            }
            Err(e) => s.error = Some(format!("Couldn't read the to-dos on this phone: {e}")),
        }
    }
    s.spawn(|| match Api::restore() {
        Some(api) => Msg::Restored(Some(Arc::new(api)), None),
        None => Msg::Restored(None, SignIn::kept().map(Arc::new)),
    });
}

fn poll(s: &mut State, _: f64, tx: &mut Tx) -> bool {
    let mut changed = false;
    while let Ok(msg) = s.receive.try_recv() {
        s.receive(msg);
        changed = true;
    }
    if let Some(url) = s.open.take()
        && let Err(e) = tx.open_url(&url)
    {
        s.session = Session::SignedOut;
        s.pages_error = Some(format!("Couldn't open the browser: {e}"));
    }
    // Markdown draws an image only once it has decoded; the cache's waker
    // brings us here then.
    let decoding = s.images.values().filter(|i| !i.is_ready()).count();
    changed |= decoding != s.decoding;
    s.decoding = decoding;
    changed
}

fn on_open_url(s: &mut State, url: &str, _: &mut Tx) {
    s.answered(url);
}

fn on_visibility(s: &mut State, visible: bool, _: &mut Tx) {
    if visible {
        s.refresh();
        s.sync();
        s.send_ask();
    } else {
        s.tidy();
    }
}

/// Outlearn's colours on iOS's own type and shapes. As on outlearn.education,
/// orange marks a view's one main action and everything else is neutral.
fn theme(dark: bool, text_scale: f32) -> Kit {
    let hex =
        |light: &str, night: &str| rune::hex(if dark { night } else { light }).expect("a colour");
    // rune-kit's type is sized for a desktop; 1.2 brings body text to 17 pt.
    let mut k = Kit::from_palette_focus(
        PaletteSeed {
            bg: hex("#f2efe9", "#221f1a"),
            fg: hex("#221f1a", "#e9e5dc"),
            accent: hex("#cc461a", "#cc461a"),
        },
        PaletteFocus::Ink,
    )
    .with_touch_controls(true)
    .with_text_scale(1.2 * text_scale);
    // Cards, fields and buttons lie on the page as white paper.
    k.c.bg_base = hex("#ffffff", "#2c2924");
    k.c.bg_button_neutral = k.c.bg_base;
    k.c.layer_01 = hex("#e9e5dc", "#2c2924");
    k.c.text_muted = hex("#67655f", "#a19c92");
    // Links are underlined ink.
    k.c.text_accent = k.c.text_base;
    k.radius = Radius {
        xs: 4.0,
        sm: 6.0,
        md: 10.0,
        lg: 12.0,
        xl: 14.0,
    };
    let dialog = DialogMetrics {
        radius: 20.0,
        fill: Some(hex("#ffffff", "#2c2924")),
        ..DialogMetrics::kit(&k)
    };
    k.metrics.dialog = Some(dialog);
    matte(&k, k.c.bg_contrast, k.c.text_contrast)
}

/// Solid buttons in a flat colour, without the kit's sheen and shadow.
fn matte(k: &Kit, fill: Color, label: Color) -> Kit {
    let mut k = k.clone();
    k.c.bg_contrast = fill;
    k.c.text_contrast = label;
    // What the sheen is mixed from.
    k.c.white = fill;
    k.elevation.button_contrast.clear();
    k
}

/// The kit for a view's one main action.
fn main_action(k: &Kit) -> Kit {
    matte(k, k.c.bg_accent, Color::WHITE)
}

/// A tab's first screen, under iOS's large title.
fn titled(title: &str, action: Option<El>, content: El, top: f32, k: &Kit) -> El {
    let bar = row()
        .w_full()
        .pl(MARGIN)
        .pr(4.0)
        .h(52.0)
        .items_center()
        .child(
            text(title.to_owned())
                .font(
                    TextStyle {
                        size: 34.0,
                        weight: 700.0,
                        ..k.ty.body
                    }
                    .lh(41.0),
                )
                .color(k.c.text_base)
                .truncate()
                .role("heading")
                .grow(1.0)
                .min_w(0.0),
        )
        .children(action);
    col()
        .w_full()
        .h_full()
        .pt(top)
        .child(bar)
        .child(col().w_full().grow(1.0).min_h(0.0).child(content))
}

/// Rows on one card, as iOS groups them, with a line between each.
fn card(rows: Vec<El>, k: &Kit) -> El {
    let mut card = col()
        .mx(MARGIN)
        .radius(CARD)
        .clip_rounded(CARD)
        .fill(k.c.bg_base);
    for (i, row) in rows.into_iter().enumerate() {
        if i > 0 {
            card = card.child(rune::hairline(k.c.border_strong).ml(MARGIN));
        }
        card = card.child(row);
    }
    card
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    let k = theme(cx.system_dark(), cx.system_text_scale());
    // The stack's page shadow shows along the screen's edge even at rest.
    let mut flat = k.clone();
    flat.elevation.floating.clear();
    let [top, _, bottom, _] = cx.safe_area();
    let keyboard = cx.keyboard_inset();
    // The tabs ride above the keyboard, which is up from launch and would
    // otherwise hide the way to Pages.
    let root = |screen: El| {
        let root = col().w_full().h_full().fill(k.c.page).child(
            col()
                .key("screen")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .child(screen),
        );
        let root = if keyboard > 0.0 {
            root.child(tab_bar(s, 4.0, &k)).pb(keyboard)
        } else {
            root.child(tab_bar(s, bottom, &k))
        };
        let mut layer = Vec::new();
        sign_out_dialog(s, &k, &mut layer);
        root.children(layer)
    };
    let stack = match s.tab {
        Tab::Todos => NavigationStack::new("todos-nav", &s.todos)
            .bind(|s: &mut State| &mut s.todos)
            .page(|screen| match screen {
                Screen::Topics => NavigationPage::new("topics", "Add to", topics(s, &k))
                    .bar_fill(k.c.page)
                    // Choosing one leads back to typing.
                    .focus_return("draft"),
                _ => NavigationPage::new(
                    "todos",
                    "To-dos",
                    titled("To-dos", None, todos(s, &k), top, &k),
                )
                .hide_bar(true),
            }),
        Tab::Ask => return root(titled("Ask", None, ask_view(s, &k), top, &k)),
        Tab::Pages => NavigationStack::new("pages-nav", &s.pages)
            .bind(|s: &mut State| &mut s.pages)
            .page(|screen| match screen {
                Screen::Page { space, page } => NavigationPage::new(
                    format!("page/{page}"),
                    page_title(s, space, page),
                    page_view(s, space, page, &k),
                )
                .back_label("Pages")
                .bar_fill(k.c.page),
                _ => {
                    let sign_out = matches!(s.session, Session::SignedIn(_)).then(|| {
                        Button::new("Sign out")
                            .variant(ButtonVariant::GhostMuted)
                            .on_press(|s: &mut State| s.leaving = true)
                            .build(&k)
                            .key("sign-out")
                    });
                    NavigationPage::new(
                        "pages",
                        "Pages",
                        titled("Pages", sign_out, pages(s, &k), top, &k),
                    )
                    .hide_bar(true)
                }
            }),
    };
    root(
        stack
            .with_cx(cx)
            .pad_bottom_safe_area(false)
            .reduced_motion(cx.is_reduced_motion())
            .build(&flat),
    )
}

fn sign_out_dialog(s: &State, k: &Kit, layer: &mut Vec<El>) {
    let unsent = s
        .store
        .todos
        .iter()
        .filter(|t| t.at.is_some() && t.waiting())
        .count();
    let mut lines = vec!["Your notes stay on the server.".to_owned()];
    if unsent > 0 {
        let ticks = if unsent == 1 { "tick" } else { "ticks" };
        lines.push(format!("{unsent} {ticks} not sent yet will be lost."));
    }
    let close = |s: &mut State| s.leaving = false;
    Dialog::alert("sign-out-dialog", "Sign out?")
        .description(lines.join(" "))
        .width(320.0)
        .fit()
        .close_button(false)
        .open(s.leaving)
        .on_close(close)
        .child(
            row()
                .w_full()
                .padding(16.0)
                .gap(8.0)
                .justify_end()
                .child(
                    Button::new("Cancel")
                        .variant(ButtonVariant::Ghost)
                        .on_press(close)
                        .build(k)
                        .key("stay"),
                )
                .child(
                    Button::new("Sign out")
                        .variant(ButtonVariant::Contrast)
                        .on_press(|s: &mut State| {
                            s.leaving = false;
                            s.sign_out();
                        })
                        .build(k)
                        .key("leave"),
                ),
        )
        .build(k, layer);
}

/// Lucide's list-checks, sparkles and file-text.
static TODOS_ICON: Icon = Icon {
    name: "notes-todos",
    view: 24.0,
    body: r#"<path d="M13 5h8M13 12h8M13 19h8M3 17l2 2 4-4M3 7l2 2 4-4" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"#,
};
static ASK_ICON: Icon = Icon {
    name: "notes-ask",
    view: 24.0,
    body: r#"<path d="M11.017 2.814a1 1 0 0 1 1.966 0l1.051 5.558a2 2 0 0 0 1.594 1.594l5.558 1.051a1 1 0 0 1 0 1.966l-5.558 1.051a2 2 0 0 0-1.594 1.594l-1.051 5.558a1 1 0 0 1-1.966 0l-1.051-5.558a2 2 0 0 0-1.594-1.594l-5.558-1.051a1 1 0 0 1 0-1.966l5.558-1.051a2 2 0 0 0 1.594-1.594zM20 2v4M22 4h-4" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"#,
};
static PAGES_ICON: Icon = Icon {
    name: "notes-pages",
    view: 24.0,
    body: r#"<path d="M15 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7zM14 2v4a2 2 0 0 0 2 2h4M10 9H8M16 13H8M16 17H8" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"#,
};

fn tab_bar(s: &State, bottom: f32, k: &Kit) -> El {
    let tab = |tab: Tab, key: &'static str, label: &'static str, icon: &'static Icon| {
        let on = s.tab == tab;
        let color = if on { k.c.text_base } else { k.c.text_muted };
        col()
            .key(key)
            .role("tab")
            .label(label)
            .checked(on)
            .grow(1.0)
            .h(TAB_BAR)
            .pt(4.0)
            .gap(4.5)
            .items_center()
            .child(rune::icon(icon, 26.0).color(color))
            .child(
                text(label)
                    .font(
                        TextStyle {
                            size: 10.0,
                            weight: 500.0,
                            ..k.ty.small
                        }
                        .lh(12.0),
                    )
                    .color(color),
            )
            .on_press(move |s: &mut State| s.show(tab))
    };
    col()
        .key("tabs")
        .role("tablist")
        .w_full()
        .pb(bottom)
        .child(el().w_full().h(1.0).fill(k.c.border_strong).hairline())
        .child(
            row()
                .w_full()
                .child(tab(Tab::Todos, "tab/todos", "To-dos", &TODOS_ICON))
                .child(tab(Tab::Ask, "tab/ask", "Ask", &ASK_ICON))
                .child(tab(Tab::Pages, "tab/pages", "Pages", &PAGES_ICON)),
        )
}

fn scroll(key: &'static str, body: El) -> El {
    col()
        .key(key)
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .scroll(ScrollSpec::default())
        .keyboard_dismiss_mode(KeyboardDismissMode::OnDrag)
        .child(body)
}

fn todos(s: &State, k: &Kit) -> El {
    let c = &k.c;
    let page = s.topic.as_ref().map_or("To-dos", |t| t.title.as_str());
    // A plain field sets its own text in by 8.
    let field = row()
        .w_full()
        .h(48.0)
        .px(MARGIN - 8.0)
        .items_center()
        .child(
            TextInput::new(&s.draft)
                .label("Add a to-do")
                .placeholder("Add a to-do")
                .enter_key_hint(rune::EnterKeyHint::Done)
                .on_edit(|s: &mut State| &mut s.draft)
                .on_submit(|s: &mut State, tx: &mut Tx| {
                    if let Some(key) = s.add() {
                        // It may land below the keyboard.
                        tx.scroll_into_view(format!("todo/{key}"));
                    }
                    tx.focus("draft", false);
                })
                .plain()
                .build(k)
                .key("draft")
                .w_full()
                // Coming back from Pages is to look, so the keyboard stays down.
                .on_mount(|s: &mut State, tx: &mut Tx| {
                    if std::mem::take(&mut s.ready) {
                        tx.focus("draft", false);
                    }
                }),
        );
    let into = row()
        .key("topic")
        .role("button")
        .label(format!("Add to: {page}"))
        .w_full()
        .h(44.0)
        .px(MARGIN)
        .gap(8.0)
        .items_center()
        .press_fill(c.pressed)
        .child(text("Add to").font(k.ty.ui).color(c.text_muted))
        .child(
            text(page.to_owned())
                .font(k.ty.ui)
                .color(c.text_base)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        )
        .child(rune::icon(&glyphs::CHEVRON_RIGHT, 14.0).color(c.text_muted))
        .on_press(|s: &mut State, tx: &mut Tx| {
            s.refresh();
            NavigationStack::push(&mut s.todos, Screen::Topics, tx);
        });
    let add = card(vec![field, into], k).key("add").mt(4.0).mb(12.0);

    let shown: Vec<&Todo> = s
        .store
        .todos
        .iter()
        .filter(|t| !t.done || t.lingers)
        .collect();
    let mut list = col().key("list").w_full().pb(24.0);
    if shown.is_empty() {
        list = list.child(note("Nothing to do.", k));
    }
    // One group per topic: those without one first, then as first used.
    // By page, whose title may have changed since a to-do was added here.
    let page = |t: &Todo| t.topic.as_ref().map(|t| t.page.clone());
    let mut topics: Vec<Option<&Topic>> = vec![None];
    for t in &shown {
        if !topics
            .iter()
            .any(|seen| seen.map(|s| s.page.clone()) == page(t))
        {
            topics.push(t.topic.as_ref());
        }
    }
    for topic in topics {
        let on = topic.map(|t| t.page.clone());
        let items: Vec<&&Todo> = shown.iter().filter(|t| page(t) == on).collect();
        if items.is_empty() {
            continue;
        }
        if let Some(topic) = topic {
            let name = match s.team_name(&topic.space) {
                Some(space) => format!("{space} · {}", topic.title),
                None => topic.title.clone(),
            };
            let (space, page) = (topic.space.clone(), topic.page.clone());
            list = list.child(
                row()
                    .key(format!("topic/{}", topic.page))
                    .role("button")
                    .label(format!("Open {name}"))
                    .w_full()
                    .items_center()
                    .child(heading(&name, 2.0 * MARGIN, k).pr(4.0).min_w(0.0))
                    .child(
                        rune::icon(&glyphs::CHEVRON_RIGHT, 14.0)
                            .color(c.text_muted)
                            .mt(16.0),
                    )
                    .on_press(move |s: &mut State, tx: &mut Tx| {
                        s.show_page(space.clone(), page.clone(), tx)
                    }),
            );
        }
        list = list.child(card(items.into_iter().map(|t| todo_row(t, k)).collect(), k));
    }
    let mut body = col().w_full().h_full().child(add);
    if let Some(error) = &s.error {
        body = body.child(note(error, k).key("error").color(c.text_base));
    }
    if let Some(banner) = banner(s, k) {
        body = body.child(banner);
    }
    body.child(scroll("todos-scroll", list))
}

/// Whether to-dos are reaching the server, when they aren't, and what to do
/// about it. Above the list, where neither the keyboard nor a long list hides
/// it.
fn banner(s: &State, k: &Kit) -> Option<El> {
    let action = |label: &str, key: &str, act: fn(&mut State)| {
        Button::new(label)
            .on_press(move |s: &mut State| act(s))
            .build(k)
            .key(key.to_owned())
            .shrink_by(0.0)
    };
    let (message, button) = match &s.session {
        Session::Starting => return None,
        Session::SignedOut => (
            match &s.pages_error {
                Some(error) => error.clone(),
                None if s.tab == Tab::Ask => "Sign in to ask about your notes.".into(),
                None => "Only on this iPhone until you sign in.".into(),
            },
            Some(
                Button::new("Sign in")
                    .variant(ButtonVariant::Contrast)
                    .on_press(State::sign_in)
                    .build(&main_action(k))
                    .key("banner/sign-in")
                    .shrink_by(0.0),
            ),
        ),
        Session::SigningIn(sign_in) => (
            "Finish signing in with Safari.".into(),
            sign_in
                .is_some()
                .then(|| action("Open Safari", "banner/browser", State::reopen_browser)),
        ),
        Session::Finishing => ("Signing in…".into(), None),
        Session::SignedIn(_) => {
            let error = s.sync_error.as_ref()?;
            let waiting = s.store.todos.iter().filter(|t| t.waiting()).count();
            let message = match waiting {
                0 => error.clone(),
                1 => format!("1 change waiting to send. {error}"),
                n => format!("{n} changes waiting to send. {error}"),
            };
            (message, Some(action("Retry", "banner/retry", State::sync)))
        }
    };
    let banner = row()
        .key("banner")
        .mx(MARGIN)
        .mb(12.0)
        .pl(MARGIN)
        .pr(8.0)
        .py(8.0)
        .min_h(48.0)
        .gap(12.0)
        .items_center()
        .radius(CARD)
        .border(1.0, k.c.border_strong)
        .child(
            text(message)
                .font(k.ty.small)
                .color(k.c.text_base)
                .wrap()
                .grow(1.0)
                .min_w(0.0),
        );
    Some(match button {
        Some(button) => banner.child(button),
        None => banner,
    })
}

fn todo_row(todo: &Todo, k: &Kit) -> El {
    let c = &k.c;
    let mut check = el()
        .size(22.0, 22.0)
        .shrink_by(0.0)
        .center()
        .radius(11.0)
        .border(
            1.5,
            if todo.done {
                c.text_faint
            } else {
                c.text_muted
            },
        );
    if todo.done {
        check = check
            .fill(c.layer_03)
            .child(rune::icon(&glyphs::CHECK_SMALL, 14.0).color(c.text_muted));
    }
    let mut label = text(todo.text.clone())
        .font(k.ty.body)
        .color(if todo.done { c.text_faint } else { c.text_base })
        .wrap()
        .grow(1.0)
        .min_w(0.0);
    if todo.done {
        label = label.strike(0, todo.text.len(), None);
    }
    let key = todo.key();
    row()
        .key(format!("todo/{key}"))
        .role("checkbox")
        .label(todo.text.clone())
        .checked(todo.done)
        .w_full()
        .min_h(48.0)
        .px(MARGIN)
        .py(10.0)
        .gap(12.0)
        .items_center()
        .press_fill(c.pressed)
        .child(check)
        .child(label)
        .on_press(move |s: &mut State, tx: &mut Tx| {
            s.toggle(&key);
            tx.haptic(Haptic::Impact(ImpactStrength::Light));
        })
}

/// The assistant: what to ask, then the requests made, newest first.
fn ask_view(s: &State, k: &Kit) -> El {
    let field = TextArea::new(&s.ask)
        .label("Ask or add anything")
        .placeholder("Ask or add anything")
        .auto_grow(1, 6)
        .on_edit(|s: &mut State| &mut s.ask)
        .plain()
        .width(None)
        .build(k)
        .key("ask")
        .w_full();
    let send = Button::new("Ask")
        .variant(ButtonVariant::Contrast)
        .disabled(s.ask.text.trim().is_empty())
        .on_press(|s: &mut State, tx: &mut Tx| {
            s.ask();
            // The keyboard would cover the answer and its Undo.
            tx.blur();
        })
        .build(&main_action(k))
        .key("ask/send");
    let box_ = col()
        .w_full()
        .px(MARGIN - 8.0)
        .py(8.0)
        .gap(4.0)
        .child(field)
        .child(row().w_full().justify_end().child(send));
    let mut body = col()
        .w_full()
        .h_full()
        .child(card(vec![box_], k).mt(4.0).mb(12.0));
    if let Some(error) = &s.error {
        body = body.child(note(error, k).key("error").color(k.c.text_base));
    }
    if !matches!(s.session, Session::SignedIn(_))
        && let Some(banner) = banner(s, k)
    {
        body = body.child(banner);
    }
    let mut list = col().key("asks").w_full().pb(24.0).gap(24.0);
    if s.store.asks.is_empty() {
        list = list.child(note(
            "Add several to-dos in one go, find something in your notes, or start a page. It works in your personal Space, and you can undo what it changes.",
            k,
        ));
    }
    let sending = s.store.asks.iter().find(|a| a.waiting()).map(|a| &a.id);
    for ask in s.store.asks.iter().rev() {
        list = list.child(ask_row(s, ask, sending == Some(&ask.id), k));
    }
    body.child(scroll("ask-scroll", list))
}

/// One request, its answer, what it changed and where it looked.
fn ask_row(s: &State, ask: &Ask, sending: bool, k: &Kit) -> El {
    let c = &k.c;
    let asked = row().w_full().px(MARGIN).justify_end().child(
        text(ask.text.clone())
            .font(k.ty.body)
            .color(c.text_base)
            .wrap()
            .max_w(300.0)
            .px(14.0)
            .py(8.0)
            .radius(18.0)
            .fill(c.layer_03),
    );
    let mut item = col()
        .key(format!("ask/{}", ask.id))
        .w_full()
        .gap(8.0)
        .child(asked);
    if ask.waiting() {
        let status = match (&s.session, &s.ask_error) {
            (Session::SignedIn(_), None) if sending => "Working on it…".into(),
            (Session::SignedIn(_), Some(error)) if sending => format!("Waiting to send. {error}"),
            _ => "Waiting to send.".into(),
        };
        return item.child(note(&status, k).py(0.0));
    }
    let Some(turn) = &ask.turn else {
        let error = ask.error.as_deref().unwrap_or_default();
        return item.child(note(error, k).py(0.0).color(c.text_base));
    };
    if let Some(answer) = turn.answer.as_ref().filter(|a| !a.is_empty()) {
        item = item.child(
            col().w_full().px(MARGIN).child(
                Markdown::new(answer.clone())
                    .selectable(true)
                    .render(&MarkdownStyle::from_kit(k)),
            ),
        );
    }
    let personal = s.store.spaces.iter().find(|e| e.space.kind == "personal");
    let space = personal.map_or("personal".to_owned(), |e| e.space.id.clone());
    let open = |page: &api::PageRef| {
        let (space, page) = (space.clone(), page.id.clone());
        move |s: &mut State, tx: &mut Tx| s.show_page(space.clone(), page.clone(), tx)
    };
    let mut rows = Vec::new();
    for (i, change) in turn.changes.iter().enumerate() {
        let on = &change.page.title;
        let what = match (&*change.state, &*change.kind) {
            ("undone", _) => "Undone".into(),
            ("kept", _) => "Changed since, so not undone".into(),
            (_, "page") => "New page".into(),
            (_, "tick") => format!("Ticked on {on}"),
            (_, "untick") => format!("Unticked on {on}"),
            _ => format!("Added to {on}"),
        };
        rows.push(
            result_row(
                format!("change/{}/{i}", ask.id),
                &change.text,
                &what,
                change.state == "undone",
                k,
            )
            .on_press(open(&change.page)),
        );
    }
    for page in &turn.sources {
        rows.push(
            result_row(
                format!("source/{}/{}", ask.id, page.id),
                &page.title,
                "Open page",
                false,
                k,
            )
            .on_press(open(page)),
        );
    }
    if !rows.is_empty() {
        item = item.child(card(rows, k));
    }
    if let Some(error) = &ask.error {
        item = item.child(note(error, k).py(0.0).color(c.text_base));
    }
    if turn.changes.iter().any(|change| change.state == "made") {
        let id = ask.id.clone();
        let undoing = s.undoing.as_ref() == Some(&ask.id);
        item = item.child(
            row().w_full().px(MARGIN).child(
                Button::new(if undoing { "Undoing…" } else { "Undo" })
                    .disabled(s.undoing.is_some())
                    .on_press(move |s: &mut State, tx: &mut Tx| {
                        s.undo(id.clone());
                        // Focus would go back to the field, and the keyboard with it.
                        tx.blur();
                    })
                    .build(k)
                    .key(format!("undo/{}", ask.id)),
            ),
        );
    }
    item
}

/// A page or to-do the assistant found or changed, which opens its page.
fn result_row(key: String, title: &str, what: &str, gone: bool, k: &Kit) -> El {
    let c = &k.c;
    let mut name = text(title.to_owned())
        .font(k.ty.body)
        .color(if gone { c.text_faint } else { c.text_base })
        .wrap();
    if gone {
        name = name.strike(0, title.len(), None);
    }
    row()
        .key(key)
        .role("button")
        .label(format!("{title}. {what}"))
        .w_full()
        .min_h(48.0)
        .px(MARGIN)
        .py(8.0)
        .gap(12.0)
        .items_center()
        .press_fill(c.pressed)
        .child(
            col().grow(1.0).min_w(0.0).child(name).child(
                text(what.to_owned())
                    .font(k.ty.small)
                    .color(c.text_muted)
                    .wrap(),
            ),
        )
        .child(rune::icon(&glyphs::CHEVRON_RIGHT, 14.0).color(c.text_muted))
}

fn topics(s: &State, k: &Kit) -> El {
    let choose = |topic: Option<Topic>| {
        move |s: &mut State, tx: &mut Tx| {
            s.topic = topic.clone();
            NavigationStack::pop(&mut s.todos, tx);
        }
    };
    let tick = |on: bool| on.then(|| rune::icon(&glyphs::CHECK_SMALL, 22.0).color(k.c.text_base));
    let inbox = page_row(
        "choose/none".into(),
        "To-dos",
        0,
        tick(s.topic.is_none()),
        k,
    )
    .on_press(choose(None));
    let mut list = col().w_full().pt(12.0).pb(24.0).child(card(vec![inbox], k));
    // A viewer can't add to a Space's pages.
    for entry in s.store.spaces.iter().filter(|e| e.space.role != "viewer") {
        let rows: Vec<El> = entry
            .pages
            .iter()
            // That's the first row.
            .filter(|page| !is_inbox(&entry.space.kind, &page.path))
            .map(|page| {
                let topic = Topic {
                    space: entry.space.id.clone(),
                    page: page.id.clone(),
                    title: page.title.clone(),
                };
                let on = s.topic.as_ref() == Some(&topic);
                page_row(
                    format!("choose/{}", page.id),
                    &page.title,
                    depth(page),
                    tick(on),
                    k,
                )
                .on_press(choose(Some(topic)))
            })
            .collect();
        if rows.is_empty() {
            continue;
        }
        list = list
            .child(
                heading(&entry.space.name, 2.0 * MARGIN, k)
                    .key(format!("space/{}", entry.space.id)),
            )
            .child(card(rows, k));
    }
    if s.store.spaces.is_empty() {
        list = list.child(note("Sign in to choose a page.", k));
    }
    scroll("topics-scroll", list)
}

/// A page in a list, set in under the page it belongs to.
fn page_row(key: String, title: &str, depth: usize, trailing: Option<El>, k: &Kit) -> El {
    row()
        .key(key)
        .role("button")
        .label(title.to_owned())
        .w_full()
        .min_h(48.0)
        .pl(MARGIN + 16.0 * depth as f32)
        .pr(MARGIN)
        .py(10.0)
        .gap(12.0)
        .items_center()
        .press_fill(k.c.pressed)
        .child(
            text(title.to_owned())
                .font(k.ty.body)
                .color(k.c.text_base)
                .truncate()
                .grow(1.0)
                .min_w(0.0),
        )
        .children(trailing)
}

/// The tree comes from paths: `a/b` sits under `a`.
fn depth(page: &PageSummary) -> usize {
    page.path.matches('/').count().min(6)
}

fn pages(s: &State, k: &Kit) -> El {
    if !matches!(s.session, Session::SignedIn(_)) {
        return sign_in(s, k);
    }
    let mut list = col().w_full().pb(24.0);
    if let Some(error) = &s.pages_error {
        list = list.child(note(error, k).key("error"));
    } else if s.store.spaces.is_empty() {
        list = list.child(note("Loading…", k));
    }
    for entry in &s.store.spaces {
        list = list.child(
            heading(&entry.space.name, 2.0 * MARGIN, k).key(format!("space/{}", entry.space.id)),
        );
        if entry.pages.is_empty() {
            list = list.child(note("No pages.", k).px(2.0 * MARGIN));
            continue;
        }
        let rows = entry.pages.iter().map(|page| {
            let (space, id) = (entry.space.id.clone(), page.id.clone());
            let chevron = rune::icon(&glyphs::CHEVRON_RIGHT, 16.0).color(k.c.text_muted);
            page_row(
                format!("page/{}", page.id),
                &page.title,
                depth(page),
                Some(chevron),
                k,
            )
            .on_press(move |s: &mut State, tx: &mut Tx| s.open_page(space.clone(), id.clone(), tx))
        });
        list = list.child(card(rows.collect(), k));
    }
    scroll("pages-scroll", list)
}

fn sign_in(s: &State, k: &Kit) -> El {
    let button = |label: &str, key: &'static str| {
        Button::new(label)
            .control_size(ControlSize::Large)
            .variant(ButtonVariant::Contrast)
            .on_press(match key {
                "browser" => State::reopen_browser as fn(&mut State),
                _ => State::sign_in,
            })
            .build(&main_action(k))
            .key(key)
            .w_full()
    };
    let line = |message: &str| note(message, k).px(0.0);
    let mut card = col().w_full().px(MARGIN).pt(8.0).gap(12.0);
    match &s.session {
        Session::Starting => return card.child(line("Opening…")),
        Session::Finishing => return card.child(line("Signing in…")),
        Session::SigningIn(sign_in) => {
            card = card.child(line("Finish signing in with Safari."));
            if sign_in.is_some() {
                card = card.child(button("Open Safari", "browser"));
            }
            return card.child(
                Button::new("Cancel")
                    .control_size(ControlSize::Large)
                    .on_press(|s: &mut State| s.cancel_sign_in())
                    .build(k)
                    .key("cancel")
                    .w_full(),
            );
        }
        _ => {}
    }
    card = card.child(match &s.pages_error {
        Some(error) => line(error).key("error").color(k.c.text_base),
        None => line("Sign in to read your pages and send your to-dos to them."),
    });
    // A build made for one server doesn't ask for it.
    if option_env!("NOTES_PUBLIC_URL").is_none() {
        card = card.child(
            TextInput::new(&s.server)
                .label("Server")
                .placeholder("https://notes.example.com")
                .on_edit(|s: &mut State| &mut s.server)
                .on_submit(|s: &mut State, _: &mut Tx| s.sign_in())
                .build(k)
                .key("server")
                .w_full(),
        );
    }
    card.child(button("Sign in", "sign-in"))
}

fn page_title(s: &State, space: &str, page: &str) -> String {
    s.store
        .spaces
        .iter()
        .filter(|e| e.space.id == space)
        .flat_map(|e| &e.pages)
        .find(|p| p.id == page)
        .map_or("Page".into(), |p| p.title.clone())
}

fn page_view(s: &State, space: &str, id: &str, k: &Kit) -> El {
    let body = match s.opened.get(id) {
        None | Some(Load::Loading) => note("Loading…", k),
        Some(Load::Failed(error)) => note(error, k),
        Some(Load::Ready(page)) => {
            let (space, images) = (space.to_owned(), s.images.clone());
            let (source, tasks) = ticked(page, &s.ticks);
            let (task_space, task_page) = (space.clone(), page.id.clone());
            let mut body = col().w_full().px(MARGIN).pt(16.0).pb(32.0);
            if let Some(error) = &s.pages_error {
                body = body.child(note(error, k).px(0.0).key("error").color(k.c.text_base));
            }
            // To-dos look and tick as they do on the list, with room for a thumb.
            let style = MarkdownStyle::from_kit(k).list(34.0, 12.0).task_checkbox(
                22.0,
                11.0,
                0.0,
                None,
                k.c.layer_03,
                k.c.text_muted,
                k.c.page,
                k.c.text_muted,
            );
            body.child(
                Markdown::new(source)
                    .on_task_tx(move |s: &mut State, _, at, on, tx| {
                        if let Some(n) = tasks.iter().position(|t| *t == at) {
                            s.tick_on_page(PageTick {
                                space: task_space.clone(),
                                page: task_page.clone(),
                                n,
                                count: tasks.len(),
                                on,
                            });
                            tx.haptic(Haptic::Impact(ImpactStrength::Light));
                        }
                    })
                    .selectable(true)
                    .images(move |src| images.get(src).cloned())
                    .on_link_tx(move |s: &mut State, url: &str, tx: &mut Tx| {
                        match url.strip_prefix("notes:") {
                            Some(page) => s.open_page(space.clone(), page.into(), tx),
                            // A link the phone can't open does nothing.
                            None => drop(tx.open_url(url)),
                        }
                    })
                    .render(&style),
            )
        }
    };
    scroll("page-scroll", body)
}

/// A group's name, `inset` from the edge like the rows below it.
fn heading(label: &str, inset: f32, k: &Kit) -> El {
    text(label.to_owned())
        .font(TextStyle {
            weight: 500.0,
            ..k.ty.small
        })
        .color(k.c.text_muted)
        .truncate()
        .px(inset)
        .pt(20.0)
        .pb(4.0)
}

fn note(message: &str, k: &Kit) -> El {
    text(message.to_owned())
        .font(k.ty.ui)
        .color(k.c.text_muted)
        .wrap()
        .px(MARGIN)
        .py(8.0)
}

/// Sample data for headless scenes.
fn sample(s: &mut State) {
    let summary = |id: &str, path: &str, title: &str| PageSummary {
        id: id.into(),
        path: path.into(),
        title: title.into(),
        ..Default::default()
    };
    let space = |id: &str, kind: &str, name: &str| Space {
        id: id.into(),
        kind: kind.into(),
        name: name.into(),
        role: "owner".into(),
    };
    s.session = Session::SignedOut;
    s.store.spaces = vec![
        SpacePages {
            space: space("sp_personal", "personal", "My notes"),
            pages: vec![
                summary("pg_garden", "garden", "Garden"),
                summary("pg_beds", "garden/beds", "Raised beds"),
            ],
        },
        SpacePages {
            space: space("sp_team", "team", "Notes team"),
            pages: vec![summary("pg_releases", "releases", "Releases")],
        },
    ];
    let garden = Topic {
        space: "sp_personal".into(),
        page: "pg_garden".into(),
        title: "Garden".into(),
    };
    for (id, text, topic, done) in [
        ("a", "Renew passport", None, false),
        ("b", "Book the car in for its service", None, true),
        (
            "c",
            "Order enough soil for the two new beds, and check they deliver on a Saturday",
            Some(garden.clone()),
            false,
        ),
        ("d", "Prune the lemon tree", Some(garden), false),
    ] {
        s.store.todos.push(Todo {
            id: id.into(),
            text: text.into(),
            topic,
            done,
            lingers: done,
            ..Todo::default()
        });
    }
}

fn sample_asks(s: &mut State) {
    sample(s);
    s.tab = Tab::Ask;
    s.session = Session::SignedIn(Arc::new(Api::unreachable()));
    let page = |id: &str, title: &str| api::PageRef {
        id: id.into(),
        title: title.into(),
    };
    let change = |text: &str, page: api::PageRef, state: &str| api::Change {
        kind: "todo".into(),
        text: text.into(),
        page,
        state: state.into(),
    };
    let ask = |id: &str, text: &str, answer: &str, sources, changes| Ask {
        id: id.into(),
        text: text.into(),
        turn: Some(Turn {
            status: "done".into(),
            answer: Some(answer.into()),
            sources,
            changes,
        }),
        error: None,
    };
    s.store.asks = vec![
        ask(
            "a",
            "Remind me to buy stakes and twine",
            "Added both.",
            vec![],
            vec![
                change("Buy stakes", page("pg_garden", "Garden"), "kept"),
                change("Buy twine", page("pg_garden", "Garden"), "undone"),
            ],
        ),
        ask(
            "b",
            "How deep are the raised beds?",
            "They're 40 cm deep, with a gravel layer underneath.",
            vec![page("pg_beds", "Raised beds")],
            vec![],
        ),
        ask(
            "c",
            "Ring the nursery by Thursday, and I need sunscreen",
            "Added both to-dos.",
            vec![],
            vec![
                change(
                    "Ring the nursery by Thursday",
                    page("pg_garden", "Garden"),
                    "made",
                ),
                change("Buy sunscreen", page("pg_todos", "To-dos"), "made"),
            ],
        ),
        Ask {
            id: "d".into(),
            text: "Which seeds did I order last spring?".into(),
            turn: None,
            error: None,
        },
    ];
}

fn sample_page(s: &mut State) {
    sample(s);
    #[derive(Deserialize)]
    struct Fixture {
        title: String,
        blocks: Vec<api::Block>,
    }
    let fixture: Fixture =
        serde_json::from_str(include_str!("../../spec/fixtures/rich/basic.json")).expect("fixture");
    s.tab = Tab::Pages;
    let page = Page {
        id: "pg_garden".into(),
        path: "garden".into(),
        title: fixture.title,
        tags: vec![],
        updated_at: "2026-12-04T07:59:06.541Z".into(),
        updated_by: None,
        format: "rich".into(),
        blocks: fixture.blocks,
    };
    s.opened.insert(page.id.clone(), Load::Ready(page));
    drop(s.pages.push(Screen::Page {
        space: "sp_personal".into(),
        page: "pg_garden".into(),
    }));
    s.pages.settle();
}

pub fn run() {
    App::new(AppSpec {
        setup: Some(setup),
        poll: Some(poll),
        scenes: &[
            ("todos", sample),
            ("empty", |s| s.session = Session::SignedOut),
            ("topics", |s| {
                sample(s);
                drop(s.todos.push(Screen::Topics));
                s.todos.settle();
            }),
            ("signed-out", |s| {
                s.session = Session::SignedOut;
                s.tab = Tab::Pages;
            }),
            ("ask", sample_asks),
            ("ask-empty", |s| {
                s.session = Session::SignedOut;
                s.tab = Tab::Ask;
            }),
            ("page", sample_page),
        ],
        // San Francisco, which iOS keeps under these names.
        families: ("System Font", ".SF UI Mono"),
        ..AppSpec::new("Notes", (390.0, 844.0), init, view)
    })
    .on_open_url(on_open_url)
    .on_visibility(on_visibility)
    .run();
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Key, KeyEvent, Runtime};

    fn runtime(s: State) -> Runtime<State> {
        let mut rt = Runtime::new(s, view, (390.0, 844.0), Env::new(false, 3.0));
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        rt
    }

    fn tap(rt: &mut Runtime<State>, key: &str) {
        let (x, y) = rt.find(key).unwrap_or_else(|| panic!("no {key}"));
        rt.pointer_down(x, y);
        rt.pointer_up(x, y);
        // A screen sliding in takes no taps until it lands.
        for _ in 0..60 {
            rt.frame(1.0 / 60.0);
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("notes-{name}-{}", api::random_token()));
        dir.join("phone.json")
    }

    #[test]
    fn typing_at_launch_adds_to_dos_that_outlive_the_app() {
        let path = scratch("add");
        let mut s = init();
        s.path = Some(path.clone());
        let mut rt = runtime(s);
        for word in ["Milk", "Eggs"] {
            rt.key(KeyEvent::from(Key::Text(word.into())));
            rt.key(KeyEvent::from(Key::Enter));
            rt.frame(1.0 / 60.0);
        }
        // Nothing typed adds nothing.
        rt.key(KeyEvent::from(Key::Enter));
        let first = rt.state.store.todos[0].id.clone();
        tap(&mut rt, &format!("todo/{first}"));
        let kept = Store::load(&path).expect("reads").todos;
        let kept: Vec<_> = kept.iter().map(|t| (t.text.as_str(), t.done)).collect();
        assert_eq!(kept, [("Milk", true), ("Eggs", false)]);

        // A ticked to-do stays until the list is left.
        assert!(rt.find(&format!("todo/{first}")).is_some());
        tap(&mut rt, "tab/pages");
        tap(&mut rt, "tab/todos");
        assert!(rt.find(&format!("todo/{first}")).is_none());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_request_is_kept_until_the_server_answers_and_can_be_undone() {
        let path = scratch("ask");
        let mut s = init();
        s.path = Some(path.clone());
        s.tab = Tab::Ask;
        let api = Arc::new(Api::unreachable());
        let mut rt = runtime(s);
        tap(&mut rt, "ask");
        rt.key(KeyEvent::from(Key::Text("Buy milk and eggs".into())));
        rt.frame(1.0 / 60.0);
        tap(&mut rt, "ask/send");
        assert_eq!(rt.state.ask.text, "");
        let kept = Store::load(&path).expect("reads").asks;
        assert_eq!(kept.len(), 1);
        let id = kept[0].id.clone();

        // Signed in, but out of reach: it's still to go, under the same ID.
        rt.state.session = Session::SignedIn(api.clone());
        let answer = |s: &mut State, result| {
            s.asking = true;
            s.receive(Msg::Answered(api.clone(), id.clone(), result));
        };
        rt.update(|s, _| answer(s, Err(api::Error::Other("No connection.".into()))));
        assert!(rt.state.store.asks[0].waiting() && rt.state.retrying);

        let turn = |status: &str, state: &str| Turn {
            status: status.into(),
            answer: Some("Added it.".into()),
            sources: vec![],
            changes: vec![api::Change {
                kind: "todo".into(),
                text: "Buy milk".into(),
                page: api::PageRef {
                    id: "pg_todos".into(),
                    title: "To-dos".into(),
                },
                state: state.into(),
            }],
        };
        let undo = format!("undo/{id}");
        // Still running there: no undoing yet, and it asks again at once.
        rt.update(|s, _| answer(s, Ok(turn("running", "made"))));
        rt.frame(1.0 / 60.0);
        assert!(rt.state.asking && rt.find(&undo).is_none());
        rt.update(|s, _| answer(s, Ok(turn("done", "made"))));
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.asking);
        tap(&mut rt, &undo);
        assert_eq!(rt.state.undoing.as_deref(), Some(&*id));
        rt.update(|s, _| s.receive(Msg::Undone(id.clone(), Ok(turn("done", "undone")))));
        rt.frame(1.0 / 60.0);
        assert!(rt.find(&undo).is_none());
        let kept = Store::load(&path).expect("reads").asks;
        assert_eq!(kept[0].turn, Some(turn("done", "undone")));

        // One the server won't take doesn't hold up the next.
        for text in ["Refused", "Next"] {
            rt.state.ask = TextEdit::new(text.to_owned());
            rt.state.ask();
        }
        let refused = rt.state.store.asks[1].id.clone();
        rt.state.receive(Msg::Answered(
            api.clone(),
            refused,
            Err(api::Error::Refused("Too long.".into())),
        ));
        let waiting: Vec<bool> = rt.state.store.asks.iter().map(Ask::waiting).collect();
        assert_eq!(waiting, [false, false, true]);
        assert!(rt.state.asking);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_to_do_that_cant_be_saved_stays_in_the_field() {
        let blocker = scratch("blocked").parent().unwrap().to_path_buf();
        std::fs::write(&blocker, "a file where the folder should be").unwrap();
        let mut s = init();
        s.path = Some(blocker.join("phone.json"));
        s.draft = TextEdit::new("Milk");
        s.add();
        assert_eq!(s.draft.text, "Milk");
        assert!(s.store.todos.is_empty() && s.error.is_some());
        std::fs::remove_file(blocker).ok();
    }

    #[test]
    fn a_chosen_topic_goes_on_the_next_to_do() {
        let path = scratch("topic");
        let mut s = init();
        sample(&mut s);
        s.path = Some(path.clone());
        let mut rt = runtime(s);
        tap(&mut rt, "topic");
        assert_eq!(rt.state.todos.top(), &Screen::Topics);
        tap(&mut rt, "choose/pg_beds");
        rt.state.draft = TextEdit::new("Buy timber");
        rt.state.add();
        let todo = rt.state.store.todos.last().unwrap();
        let topic = todo
            .topic
            .as_ref()
            .map(|t| (t.space.as_str(), t.page.as_str()));
        assert_eq!(topic, Some(("sp_personal", "pg_beds")));
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    fn on(page: &str, id: &str, text: &str, checked: bool) -> Todo {
        Todo {
            id: id.into(),
            text: text.into(),
            done: checked,
            checked,
            at: Some(Place {
                space: "sp".into(),
                page: page.into(),
            }),
            ..Todo::default()
        }
    }

    fn texts(todos: &[Todo]) -> Vec<(&str, bool)> {
        todos.iter().map(|t| (t.text.as_str(), t.done)).collect()
    }

    #[test]
    fn a_sync_keeps_what_changed_here_while_it_ran() {
        let new = |id: &str, text: &str| Todo {
            id: id.into(),
            text: text.into(),
            ..Todo::default()
        };
        let mut ticked_since = on("pg_a", "same", "Ticked during the sync", false);
        ticked_since.done = true;
        ticked_since.lingers = true;
        let mut todos = vec![
            new("sentsentsent", "Sent"),
            // The same block ID on another page is another to-do.
            on("pg_b", "same", "Other page", false),
            ticked_since,
            on("pg_a", "gone", "Deleted on the server", false),
            new("newnewnewnew", "Added during the sync"),
        ];
        let synced = || Synced {
            added: vec![(
                "sentsentsent".into(),
                Place {
                    space: "sp".into(),
                    page: "pg_md".into(),
                },
            )],
            settled: vec![],
            list: Some(vec![
                on("pg_a", "same", "Ticked during the sync", false),
                on("pg_a", "old", "Done long ago", true),
                on("pg_b", "same", "Other page, reworded", false),
                on("pg_md", "sentsentsent.0", "Sent", false),
            ]),
            error: None,
        };
        merge(&mut todos, synced());
        let expected = [
            ("Ticked during the sync", true),
            ("Other page, reworded", false),
            ("Sent", false),
            ("Added during the sync", false),
        ];
        assert_eq!(texts(&todos), expected);
        let waiting: Vec<bool> = todos.iter().map(Todo::waiting).collect();
        assert_eq!(waiting, [true, false, false, true]);

        // Without a list, nothing goes but what was sent is known to be.
        let mut todos = vec![new("sentsentsent", "Sent"), new("newnewnewnew", "New")];
        merge(
            &mut todos,
            Synced {
                list: None,
                ..synced()
            },
        );
        let waiting: Vec<bool> = todos.iter().map(Todo::waiting).collect();
        assert_eq!(waiting, [false, true]);
    }

    #[test]
    fn a_tick_undone_while_it_was_being_sent_stays_undone() {
        for ticked in [true, false] {
            let path = scratch("undo");
            let mut s = init();
            s.path = Some(path.clone());
            s.store.todos = vec![on("pg_a", "a", "Milk", !ticked)];
            let key = s.store.todos[0].key();
            s.toggle(&key);
            let sent = s.store.todos.clone();
            s.toggle(&key);
            // The server took the first change; its answer comes after the second.
            let took = |settled| Synced {
                settled,
                list: Some(vec![on("pg_a", "a", "Milk", ticked)]),
                ..Synced::default()
            };
            let settled = vec![(sent[0].key(), sent[0].done)];
            // Or that answer was lost, and only a later list shows it.
            for synced in [took(settled), took(vec![])] {
                let mut todos = s.store.todos.clone();
                merge(&mut todos, synced);
                assert_eq!(texts(&todos), [("Milk", !ticked)]);
                assert!(todos[0].waiting(), "the second change still has to go");
                // Once that's sent too, nothing waits.
                let settled = vec![(key.clone(), !ticked)];
                let list = Some(vec![on("pg_a", "a", "Milk", !ticked)]);
                merge(
                    &mut todos,
                    Synced {
                        settled,
                        list,
                        ..Synced::default()
                    },
                );
                assert!(!todos.iter().any(Todo::waiting));
            }
            std::fs::remove_dir_all(path.parent().unwrap()).ok();
        }
    }

    #[test]
    fn quick_taps_on_a_page_all_count_in_order() {
        let page = |marks: [&str; 2]| -> Page {
            let text = format!("- [{}] Bread\n- [{}] Cheese", marks[0], marks[1]);
            serde_json::from_value(serde_json::json!({
                "id": "pg", "path": "shopping", "title": "Shopping", "updatedAt": "",
                "format": "simple", "blocks": [{ "id": "a", "type": "list", "text": text }],
            }))
            .unwrap()
        };
        let tick = |n, on| PageTick {
            space: "sp".into(),
            page: "pg".into(),
            n,
            count: 2,
            on,
        };
        let shows = |s: &State| {
            let Some(Load::Ready(page)) = s.opened.get("pg") else {
                panic!("no page");
            };
            let (source, tasks) = ticked(page, &s.ticks);
            tasks
                .iter()
                .map(|at| source[*at..].starts_with("[x]"))
                .collect::<Vec<_>>()
        };
        let mut s = init();
        s.session = Session::SignedIn(Arc::new(Api::unreachable()));
        s.opened.insert("pg".into(), Load::Ready(page([" ", " "])));
        let taps = |s: &mut State| {
            s.tick_on_page(tick(0, true));
            s.tick_on_page(tick(1, true));
            s.tick_on_page(tick(0, false));
        };
        taps(&mut s);
        assert_eq!(shows(&s), [false, true]);
        // Each answer brings the page as the server has it by then.
        for (marks, left) in [(["x", " "], 2), (["x", "x"], 1), ([" ", "x"], 0)] {
            s.receive(Msg::Ticked("pg".into(), Ok(()), Ok(page(marks))));
            assert_eq!(shows(&s), [false, true]);
            assert_eq!(s.ticks.len(), left);
        }

        // One turned down takes the later ones with it, and says so.
        s.opened.insert("pg".into(), Load::Ready(page([" ", " "])));
        taps(&mut s);
        let refused = Err(api::Error::Conflict("Changed".into()));
        s.receive(Msg::Ticked("pg".into(), refused, Ok(page([" ", " "]))));
        assert_eq!(shows(&s), [false, false]);
        assert!(s.ticks.is_empty() && s.pages_error.is_some());
    }

    #[test]
    fn a_tick_the_server_turned_down_comes_undone() {
        let mut todo = on("pg_a", "a", "Old words", false);
        todo.done = true;
        todo.lingers = true;
        let settled = vec![(todo.key(), true)];
        let mut todos = vec![todo];
        merge(
            &mut todos,
            Synced {
                settled,
                list: Some(vec![on("pg_a", "a", "New words", false)]),
                ..Synced::default()
            },
        );
        assert_eq!(texts(&todos), [("New words", false)]);
        assert!(!todos[0].waiting());
    }
}

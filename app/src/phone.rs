//! Notes for iPhone: a To-dos list that's ready to type into, and your pages
//! to read.
//!
//! To-dos live in a file on the phone, so adding one needs no connection and
//! no sign-in. Once signed in, [`sync`] sends what changed here and brings back
//! the to-dos on every page, which is where the server keeps them. The Spaces
//! and page lists are kept in the same file, so the topic picker works offline
//! too.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use rune::{
    App, AppSpec, Cx, El, Image, ImageCache, KeyboardDismissMode, ScrollSpec, TextEdit, TextStyle,
    Tx, Waker, col, el, row, text,
};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Kit, ListRow, Markdown, NavigationPage, NavigationStack,
    NavigationStackState, TextInput, glyphs,
};
use serde::{Deserialize, Serialize};

use crate::api::{self, Api, Page, PageSummary, SignIn, Space};
use crate::{Load, doc};

/// The scheme is the bundle ID; `bundle-ios.sh` registers it.
const REDIRECT: &str = "education.outlearn.notes:/callback";
const MARGIN: f32 = 16.0;
const TAB_BAR: f32 = 50.0;
/// Where a `ListRow`'s title starts.
const ROW_INSET: f32 = 10.0;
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
    /// Ticked since the list was opened, so still shown, struck through.
    #[serde(skip)]
    lingers: bool,
}

impl Todo {
    /// Changed here since the server last heard.
    fn waiting(&self) -> bool {
        self.at.is_none() || self.done != self.checked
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
    /// Waiting for the browser.
    SigningIn(Option<Arc<SignIn>>),
    SignedIn(Arc<Api>),
}

enum Msg {
    Restored(Option<Arc<Api>>),
    SignInReady(Result<Arc<SignIn>, String>),
    SignedIn(Result<Arc<Api>, String>),
    Spaces(Result<Vec<SpacePages>, api::Error>),
    /// A finished sync, and the session it was for.
    Synced(Arc<Api>, Synced),
    /// Time to try sending the to-dos again.
    Retry,
    Page(String, Result<Page, api::Error>),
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
    /// The pages opened, by ID, kept to show again while they reload.
    opened: HashMap<String, Load<Page>>,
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
        opened: HashMap::new(),
        images: HashMap::new(),
        cache: None,
        decoding: 0,
        error: None,
        pages_error: None,
        open: None,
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
        } else if retry && !self.retrying {
            self.retrying = true;
            self.spawn(|| {
                std::thread::sleep(RETRY);
                Msg::Retry
            });
        }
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
                self.pages_error = Some(error);
                return;
            }
        };
        self.pages_error = None;
        self.session = Session::SigningIn(None);
        self.spawn(move || {
            Msg::SignInReady(
                SignIn::begin(&server, "Notes for iPhone", REDIRECT)
                    .map(Arc::new)
                    .map_err(|e| e.to_string()),
            )
        });
    }

    /// Forgets the session and what it could read, not the to-dos the server
    /// hasn't got.
    fn sign_out(&mut self) {
        self.spawn(|| {
            Api::sign_out();
            Msg::Restored(None)
        });
        self.session = Session::SignedOut;
        self.store.spaces.clear();
        self.store.todos.retain(|t| t.at.is_none());
        self.sync_error = None;
        self.opened.clear();
        self.images.clear();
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

    fn failed(&mut self, error: api::Error) {
        if error == api::Error::SignedOut {
            self.session = Session::SignedOut;
        }
        self.pages_error = Some(error.to_string());
    }

    fn receive(&mut self, msg: Msg) {
        match msg {
            Msg::Restored(Some(api)) | Msg::SignedIn(Ok(api)) => {
                self.session = Session::SignedIn(api);
                self.pages_error = None;
                self.refresh();
                self.sync();
            }
            Msg::Synced(api, synced) => self.synced(&api, synced),
            Msg::Retry => {
                self.retrying = false;
                self.sync();
            }
            Msg::Restored(None) => {
                if matches!(self.session, Session::Starting) {
                    self.session = Session::SignedOut;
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

    /// The Space's name, for a to-do's heading.
    fn space_name(&self, id: &str) -> Option<&str> {
        let found = self.store.spaces.iter().find(|s| s.space.id == id)?;
        Some(&found.space.name)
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
    s.spawn(|| Msg::Restored(Api::restore().map(Arc::new)));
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

/// The browser's answer to a sign-in.
fn on_open_url(s: &mut State, url: &str, _: &mut Tx) {
    let Session::SigningIn(Some(sign_in)) = &s.session else {
        return;
    };
    match sign_in.code(url) {
        None => {}
        Some(Ok(code)) => {
            let sign_in = sign_in.clone();
            s.spawn(move || {
                Msg::SignedIn(
                    sign_in
                        .finish(&code)
                        .map(Arc::new)
                        .map_err(|e| e.to_string()),
                )
            });
        }
        Some(Err(error)) => {
            s.session = Session::SignedOut;
            s.pages_error = Some(error.to_string());
        }
    }
}

fn on_visibility(s: &mut State, visible: bool, _: &mut Tx) {
    if visible {
        s.refresh();
        s.sync();
    } else {
        s.tidy();
    }
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    // rune-kit's type is sized for a desktop; 1.2 brings body text to 17 pt.
    let k = Kit::neutral(cx.system_dark())
        .with_touch_controls(true)
        .with_text_scale(1.2 * cx.system_text_scale());
    let [_, _, bottom, _] = cx.safe_area();
    let keyboard = cx.keyboard_inset();
    let stack = match s.tab {
        Tab::Todos => NavigationStack::new("todos-nav", &s.todos)
            .bind(|s: &mut State| &mut s.todos)
            .page(|screen| match screen {
                Screen::Topics => NavigationPage::new("topics", "Topic", topics(s, &k)),
                _ => NavigationPage::new("todos", "To-dos", todos(s, &k)),
            }),
        Tab::Pages => NavigationStack::new("pages-nav", &s.pages)
            .bind(|s: &mut State| &mut s.pages)
            .page(|screen| match screen {
                Screen::Page { space, page } => NavigationPage::new(
                    format!("page/{page}"),
                    page_title(s, space, page),
                    page_view(s, space, page, &k),
                ),
                _ => {
                    let page = NavigationPage::new("pages", "Pages", pages(s, &k));
                    if !matches!(s.session, Session::SignedIn(_)) {
                        return page;
                    }
                    page.trailing(
                        Button::new("Sign out")
                            .variant(ButtonVariant::GhostMuted)
                            .on_press(|s: &mut State| s.sign_out())
                            .build(&k)
                            .key("sign-out"),
                    )
                }
            }),
    };
    let root = col().w_full().h_full().fill(k.c.bg_base).child(
        col().key("screen").w_full().grow(1.0).min_h(0.0).child(
            stack
                .with_cx(cx)
                .pad_bottom_safe_area(false)
                .reduced_motion(cx.is_reduced_motion())
                .build(&k),
        ),
    );
    // The tabs ride above the keyboard, which is up from launch and would
    // otherwise hide the way to Pages.
    if keyboard > 0.0 {
        root.child(tab_bar(s, 0.0, &k)).pb(keyboard)
    } else {
        root.child(tab_bar(s, bottom, &k))
    }
}

fn tab_bar(s: &State, bottom: f32, k: &Kit) -> El {
    let tab = |tab: Tab, key: &'static str, label: &'static str| {
        let on = s.tab == tab;
        row()
            .key(key)
            .role("tab")
            .label(label)
            .checked(on)
            .grow(1.0)
            .h(TAB_BAR)
            .center()
            .child(
                text(label)
                    .font(if on { k.ty.ui_medium } else { k.ty.ui })
                    .color(if on { k.c.text_base } else { k.c.text_muted }),
            )
            .on_press(move |s: &mut State| s.show(tab))
    };
    col()
        .key("tabs")
        .role("tablist")
        .w_full()
        .pb(bottom)
        .child(el().w_full().h(1.0).fill(k.c.border_base))
        .child(
            row()
                .w_full()
                .child(tab(Tab::Todos, "tab/todos", "To-dos"))
                .child(tab(Tab::Pages, "tab/pages", "Pages")),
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
    let topic = s.topic.as_ref().map_or("To-dos", |t| t.title.as_str());
    let add = col()
        .key("add")
        .w_full()
        .px(MARGIN)
        .pt(8.0)
        .pb(4.0)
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
                .build(k)
                .key("draft")
                .w_full()
                .on_mount(|_: &mut State, tx: &mut Tx| tx.focus("draft", false)),
        )
        .child(
            row()
                .key("topic")
                .role("button")
                .label(format!("Topic: {topic}"))
                .h(44.0)
                .gap(4.0)
                .items_center()
                .child(text("Topic").font(k.ty.small).color(c.text_muted))
                .child(
                    text(topic.to_owned())
                        .font(k.ty.small_medium)
                        .color(c.text_base)
                        .truncate(),
                )
                .child(rune::icon(&glyphs::CHEVRON_RIGHT, 14.0).color(c.text_muted))
                .on_press(|s: &mut State, tx: &mut Tx| {
                    s.refresh();
                    NavigationStack::push(&mut s.todos, Screen::Topics, tx);
                }),
        );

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
            let name = match s.space_name(&topic.space) {
                Some(space) => format!("{space} · {}", topic.title),
                None => topic.title.clone(),
            };
            list = list.child(heading(&name, MARGIN, k).key(format!("topic/{}", topic.page)));
        }
        for todo in items {
            list = list.child(todo_row(todo, k));
        }
    }
    if let Some(status) = status(s) {
        list = list.child(note(&status, k).key("status").pt(20.0));
    }
    let mut body = col().w_full().h_full().child(add);
    if let Some(error) = &s.error {
        body = body.child(note(error, k).key("error").color(c.text_base));
    }
    body.child(scroll("todos-scroll", list))
}

/// What hasn't reached the server, and why.
fn status(s: &State) -> Option<String> {
    if matches!(s.session, Session::SignedIn(_)) {
        let error = s.sync_error.as_ref()?;
        return Some(match s.store.todos.iter().filter(|t| t.waiting()).count() {
            0 => error.clone(),
            1 => format!("1 change waiting to send. {error}"),
            n => format!("{n} changes waiting to send. {error}"),
        });
    }
    let waiting = s.store.todos.iter().any(|t| t.at.is_none() && !t.done);
    (waiting && matches!(s.session, Session::SignedOut))
        .then(|| "Only on this iPhone. Sign in under Pages to add these to your notes.".into())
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
        check = check.child(rune::icon(&glyphs::CHECK_SMALL, 14.0).color(c.text_muted));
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
        .child(check)
        .child(label)
        .on_press(move |s: &mut State| s.toggle(&key))
}

fn topics(s: &State, k: &Kit) -> El {
    let choose = |topic: Option<Topic>| {
        move |s: &mut State, tx: &mut Tx| {
            s.topic = topic.clone();
            NavigationStack::pop(&mut s.todos, tx);
        }
    };
    let mut list = col().w_full().px(8.0).pb(24.0).child(
        ListRow::new("To-dos")
            .key("choose/none")
            .selected(s.topic.is_none())
            .on_press(choose(None))
            .build(k),
    );
    // A viewer can't add to a Space's pages.
    for entry in s.store.spaces.iter().filter(|e| e.space.role != "viewer") {
        list = list.child(
            heading(&entry.space.name, ROW_INSET, k).key(format!("space/{}", entry.space.id)),
        );
        for page in &entry.pages {
            // That's the first row.
            if is_inbox(&entry.space.kind, &page.path) {
                continue;
            }
            let topic = Topic {
                space: entry.space.id.clone(),
                page: page.id.clone(),
                title: page.title.clone(),
            };
            list = list.child(
                indented(page).child(
                    ListRow::new(page.title.clone())
                        .key(format!("choose/{}", page.id))
                        .selected(s.topic.as_ref() == Some(&topic))
                        .on_press(choose(Some(topic)))
                        .build(k)
                        .w_full(),
                ),
            );
        }
    }
    if s.store.spaces.is_empty() {
        list = list.child(note("Sign in under Pages to choose a page.", k));
    }
    scroll("topics-scroll", list)
}

/// The tree comes from paths: `a/b` sits under `a`.
fn indented(page: &PageSummary) -> El {
    let depth = page.path.matches('/').count().min(6);
    row().w_full().pl(16.0 * depth as f32)
}

fn pages(s: &State, k: &Kit) -> El {
    if !matches!(s.session, Session::SignedIn(_)) {
        return sign_in(s, k);
    }
    let mut list = col().w_full().px(8.0).pb(24.0);
    if let Some(error) = &s.pages_error {
        list = list.child(note(error, k).key("error"));
    } else if s.store.spaces.is_empty() {
        list = list.child(note("Loading…", k));
    }
    for entry in &s.store.spaces {
        list = list.child(
            heading(&entry.space.name, ROW_INSET, k).key(format!("space/{}", entry.space.id)),
        );
        if entry.pages.is_empty() {
            list = list.child(note("No pages.", k));
        }
        for page in &entry.pages {
            let (space, id) = (entry.space.id.clone(), page.id.clone());
            list = list.child(
                indented(page).child(
                    ListRow::new(page.title.clone())
                        .key(format!("page/{}", page.id))
                        .chevron()
                        .on_press(move |s: &mut State, tx: &mut Tx| {
                            s.open_page(space.clone(), id.clone(), tx)
                        })
                        .build(k)
                        .w_full(),
                ),
            );
        }
    }
    scroll("pages-scroll", list)
}

fn sign_in(s: &State, k: &Kit) -> El {
    let mut card = col().w_full().px(MARGIN).pt(16.0).gap(16.0);
    match &s.session {
        Session::Starting => return card.child(note("Opening…", k)),
        Session::SigningIn(_) => {
            card = card.child(note("Finish signing in in Safari.", k)).child(
                Button::new("Cancel")
                    .control_size(ControlSize::Large)
                    .on_press(|s: &mut State| s.session = Session::SignedOut)
                    .build(k)
                    .key("cancel"),
            );
        }
        _ => {
            card = card
                .child(
                    TextInput::new(&s.server)
                        .label("Server")
                        .placeholder("https://notes.example.com")
                        .on_edit(|s: &mut State| &mut s.server)
                        .on_submit(|s: &mut State, _: &mut Tx| s.sign_in())
                        .build(k)
                        .key("server")
                        .w_full(),
                )
                .child(
                    Button::new("Sign in")
                        .variant(ButtonVariant::Contrast)
                        .control_size(ControlSize::Large)
                        .on_press(|s: &mut State| s.sign_in())
                        .build(k)
                        .key("sign-in"),
                );
        }
    }
    if let Some(error) = &s.pages_error {
        card = card.child(note(error, k).key("error").color(k.c.text_base));
    }
    card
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
            col().w_full().px(MARGIN).pt(8.0).pb(32.0).child(
                Markdown::new(doc::markdown(page))
                    .selectable(true)
                    .images(move |src| images.get(src).cloned())
                    .on_link_tx(move |s: &mut State, url: &str, tx: &mut Tx| {
                        match url.strip_prefix("notes:") {
                            Some(page) => s.open_page(space.clone(), page.into(), tx),
                            // A link the phone can't open does nothing.
                            None => drop(tx.open_url(url)),
                        }
                    })
                    .build(k),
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
            ("page", sample_page),
        ],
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

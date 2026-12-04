//! Notes for macOS: a read-only view of your Spaces and pages, read through
//! the Notes server's JSON API.
//!
//! `cargo run -p notes-app` opens the window. Headless, with sample data:
//! `cargo run -p notes-app -- --snap out.png --scene page`.

#![forbid(unsafe_code)]

mod api;
mod view;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use rune::{AppSpec, Chrome, TextEdit, Tx, Waker};
use rune_kit::shell::PaneState;

use api::{Api, Me, Page, PageSummary, Space};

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
    pub sidebar: PaneState,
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
        sidebar: PaneState::new(260.0).range(180.0, 480.0),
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
        *self = State {
            phase: Phase::SignedOut { error },
            server: TextEdit::new(self.server.text.clone()),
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
            ..init()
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
        self.selected = Some((space.clone(), page.clone()));
        self.page = Some(Load::Loading);
        self.call(move |api| {
            let result = api.page(&space, &page);
            Msg::Page(space, page, result)
        });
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
    }

    /// A call failed: a lost session signs out, anything else shows where it happened.
    fn failed(&mut self, error: api::Error) -> Option<String> {
        if error == api::Error::SignedOut {
            self.sign_out(Some(error.to_string()));
            return None;
        }
        Some(error.to_string())
    }

    fn receive(&mut self, msg: Msg) {
        match msg {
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
                    let id = space.id.clone();
                    self.pages.entry(id.clone()).or_insert(Load::Loading);
                    self.call(move |api| {
                        let result = api.pages(&id);
                        Msg::Pages(id, result)
                    });
                }
                self.me = Some(me);
                self.spaces = Load::Ready(spaces);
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
                self.pages.insert(space, load);
            }
            Msg::Page(space, page, result) => {
                // Only the page still selected.
                if self.selected.as_ref() != Some(&(space, page)) {
                    return;
                }
                self.page = match result {
                    Ok(page) => Some(Load::Ready(page)),
                    Err(error) => self.failed(error).map(Load::Failed),
                };
            }
        }
    }
}

fn setup(s: &mut State, waker: Waker) {
    s.waker = Some(waker);
    // Headless runs (snapshots, scenes) stay off the network and Keychain.
    if rune::is_headless() {
        return;
    }
    s.spawn(|| Msg::Restored(Api::restore().map(Arc::new)));
}

fn poll(s: &mut State, _: f64, _: &mut Tx) -> bool {
    let mut changed = false;
    while let Ok(msg) = s.receive.try_recv() {
        s.receive(msg);
        changed = true;
    }
    changed
}

/// Sample data for headless scenes, from the page-format fixtures.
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
    };
    s.phase = Phase::SignedIn;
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
        blocks: Vec<api_block::Block>,
    }
    mod api_block {
        #[derive(serde::Deserialize)]
        pub struct Block {
            pub text: String,
        }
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
        markdown: fixture
            .blocks
            .iter()
            .map(|b| b.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n"),
    }));
}

fn main() {
    let spec = AppSpec {
        setup: Some(setup),
        poll: Some(poll),
        scenes: &[
            ("signed-out", |s| s.phase = Phase::SignedOut { error: None }),
            ("signing-in", |s| {
                s.phase = Phase::SigningIn {
                    url: Some("https://notes.example.com/authorize?client_id=…".into()),
                }
            }),
            ("page", sample),
            ("loading", |s| {
                sample(s);
                s.page = Some(Load::Loading);
            }),
        ],
        min_size: Some((640.0, 400.0)),
        ..AppSpec::new("Notes", (1040.0, 680.0), init, view::view)
    };
    let chrome = Chrome {
        full_size_content: true,
        traffic_lights: Some((16.0, 25.0)),
        drag_regions: true,
    };
    rune::App::new(spec).chrome(chrome).run();
}

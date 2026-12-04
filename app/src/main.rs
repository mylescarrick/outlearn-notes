//! Notes for macOS: your Spaces and pages, read and edited through the Notes
//! server's JSON API. A click on a block edits its Markdown source in place;
//! leaving the block saves it, Escape discards, and ⌘S saves a version.
//!
//! `cargo run -p notes-app` opens the window. Headless, with sample data:
//! `cargo run -p notes-app -- --snap out.png --scene page`.

#![forbid(unsafe_code)]

mod api;
mod view;

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};

use rune::{AppSpec, Chrome, KeyEvent, TextEdit, Tx, Waker};
use rune_kit::shell::PaneState;

use api::{Api, Edit, Me, Page, PageSummary, Space};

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
    /// An edit's result, the text it tried to save, and the version saved after it.
    Edited {
        space: String,
        page: String,
        result: Result<Page, api::Error>,
        text: String,
        saved: Option<Result<Option<String>, api::Error>>,
    },
    Saved(Result<Option<String>, api::Error>),
    Created(String, Result<Page, api::Error>),
}

/// The block being edited, as Markdown source.
pub struct Editing {
    pub target: Target,
    pub edit: TextEdit,
}

pub enum Target {
    /// An existing block, and its text when editing started (the server
    /// refuses the save if the block has changed since).
    Block { id: String, original: String },
    /// A new block after this one (`None`: at the top).
    New { after: Option<String> },
}

impl Target {
    /// The editor's key: the block's ID, or `new`.
    pub fn key(&self) -> &str {
        match self {
            Target::Block { id, .. } => id,
            Target::New { .. } => "new",
        }
    }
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
    pub editing: Option<Editing>,
    /// Edits on their way to the server.
    pub saving: usize,
    /// The last save's outcome, shown above the page.
    pub notice: Option<String>,
    /// What the editor binds to while no block is being edited.
    pub(crate) scratch: TextEdit,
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
        editing: None,
        saving: 0,
        notice: None,
        scratch: TextEdit::default(),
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
        self.finish_edit(false);
        self.notice = None;
        self.selected = Some((space.clone(), page.clone()));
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

    /// Starts editing a block's source, saving any block already open.
    pub fn start_edit(&mut self, block: &str) {
        self.finish_edit(false);
        let Some(Load::Ready(page)) = &self.page else {
            return;
        };
        let Some(b) = page.blocks.iter().find(|b| b.id == block) else {
            return;
        };
        let target = Target::Block {
            id: b.id.clone(),
            original: b.text.clone(),
        };
        self.editing = Some(Editing {
            target,
            edit: focused(&b.text),
        });
    }

    /// Starts a new block at the end of the page.
    pub fn add_block(&mut self) {
        self.finish_edit(false);
        let Some(Load::Ready(page)) = &self.page else {
            return;
        };
        let after = page.blocks.last().map(|b| b.id.clone());
        self.editing = Some(Editing {
            target: Target::New { after },
            edit: focused(""),
        });
    }

    pub fn cancel_edit(&mut self) {
        self.editing = None;
    }

    /// Finishes the editor with this key, if it's still the one open: a
    /// blur can arrive after a click has already opened another block.
    pub fn finish_if(&mut self, key: &str) {
        if self.editing.as_ref().is_some_and(|e| e.target.key() == key) {
            self.finish_edit(false);
        }
    }

    /// Closes the editor and sends its change, if any; with `save`, then
    /// commits a version (⌘S).
    pub fn finish_edit(&mut self, save: bool) {
        let Some((space, page)) = self.selected.clone() else {
            return;
        };
        let editing = self.editing.take();
        let edit = editing.and_then(|e| {
            let text = e.edit.text.clone();
            match e.target {
                Target::Block { id, original } if text != original => Some(Edit::Replace {
                    block: id,
                    text,
                    expect: original,
                }),
                Target::New { after } if !text.trim().is_empty() => {
                    Some(Edit::Insert { after, text })
                }
                _ => None,
            }
        });
        let Some(edit) = edit else {
            if save {
                self.call(move |api| Msg::Saved(api.save_version(&space)));
            }
            return;
        };
        // Show a changed block's new text at once; the server's answer replaces it.
        if let (Edit::Replace { block, text, .. }, Some(Load::Ready(shown))) =
            (&edit, &mut self.page)
        {
            if let Some(b) = shown.blocks.iter_mut().find(|b| &b.id == block) {
                b.text = text.clone();
            }
            shown.blocks.retain(|b| !b.text.trim().is_empty());
        }
        self.saving += 1;
        self.call(move |api| {
            let text = match &edit {
                Edit::Replace { text, .. } | Edit::Insert { text, .. } => text.clone(),
            };
            let result = api.edit(&space, &page, &[edit], None);
            let saved = (save && result.is_ok()).then(|| api.save_version(&space));
            Msg::Edited {
                space,
                page,
                result,
                text,
                saved,
            }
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
        self.finish_edit(false);
        let secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        let path = format!("untitled-{secs}");
        self.call(move |api| {
            let result = api.create_page(&space, &path, "Untitled");
            Msg::Created(space, result)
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
                    self.pages.entry(space.id.clone()).or_insert(Load::Loading);
                    self.load_pages(space.id.clone());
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
            Msg::Edited {
                space,
                page,
                result,
                text,
                saved,
            } => {
                self.saving = self.saving.saturating_sub(1);
                let shown = self.selected.as_ref() == Some(&(space.clone(), page.clone()));
                match result {
                    Ok(updated) => {
                        if shown {
                            self.page = Some(Load::Ready(updated));
                        }
                        if let Some(saved) = saved {
                            self.receive(Msg::Saved(saved));
                        }
                    }
                    Err(api::Error::Conflict(_)) => {
                        // Keep the person's text where they can copy it, and
                        // show the page as it is now.
                        self.notice = Some(format!(
                            "Not saved: someone else changed this block since you opened it. \
                             The page now shows their version. Your text:\n\n{text}"
                        ));
                        if shown {
                            self.page = Some(Load::Loading);
                            self.call(move |api| {
                                let result = api.page(&space, &page);
                                Msg::Page(space, page, result)
                            });
                        }
                    }
                    Err(error) => {
                        if let Some(message) = self.failed(error) {
                            self.notice =
                                Some(format!("Not saved: {message} Your text:\n\n{text}"));
                        }
                    }
                }
            }
            Msg::Saved(Ok(Some(commit))) => {
                self.notice = Some(format!(
                    "Saved a version ({}).",
                    &commit[..7.min(commit.len())]
                ))
            }
            Msg::Saved(Ok(None)) => self.notice = Some("No new changes to save.".into()),
            Msg::Saved(Err(error)) => {
                if let Some(message) = self.failed(error) {
                    self.notice = Some(format!("Couldn't save a version: {message}"));
                }
            }
            Msg::Created(space, Ok(page)) => {
                self.load_pages(space.clone());
                self.notice = None;
                let first = page.blocks.first().map(|b| b.id.clone());
                self.selected = Some((space, page.id.clone()));
                self.page = Some(Load::Ready(page));
                if let Some(first) = first {
                    self.start_edit(&first);
                }
            }
            Msg::Created(_, Err(error)) => {
                if let Some(message) = self.failed(error) {
                    self.notice = Some(format!("Couldn't create a page: {message}"));
                }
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

/// A focused editor holding `text`, with the caret at its end.
fn focused(text: &str) -> TextEdit {
    let mut edit = TextEdit::new(text);
    edit.anchor = edit.text.len();
    edit.focus = edit.text.len();
    edit.focused = true;
    edit
}

/// ⌘S saves a version, after saving the block being edited.
fn on_key(s: &mut State, ev: &KeyEvent, _: &mut Tx) -> bool {
    if ev.is_command('s') && s.can_edit() {
        s.finish_edit(true);
        return true;
    }
    false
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
        blocks: fixture.blocks,
    }));
}

fn main() {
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
            ("editing", |s| {
                sample(s);
                s.start_edit("09c1");
            }),
            ("conflict", |s| {
                sample(s);
                s.notice = Some(
                    "Not saved: someone else changed this block since you opened it. The page now shows their version. Your text:\n\nThe first paragraph, as I rewrote it.".into(),
                );
            }),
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

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    fn runtime(role: &str) -> Runtime<State> {
        let mut state = init();
        sample(&mut state);
        if let Load::Ready(spaces) = &mut state.spaces {
            spaces[0].role = role.into();
        }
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

    #[test]
    fn a_click_opens_a_blocks_source_and_another_click_moves_the_editor() {
        let mut rt = runtime("owner");
        tap(&mut rt, "block/b2e4");
        let editing = rt.state.editing.as_ref().expect("an editor opens");
        assert_eq!(editing.target.key(), "b2e4");
        assert_eq!(
            editing.edit.text, "- one\n- two\n\n  still two\n- three",
            "it edits the Markdown source"
        );
        assert!(rt.find("editor").is_some());

        tap(&mut rt, "block/7f3a");
        assert_eq!(
            rt.state.editing.as_ref().map(|e| e.target.key()),
            Some("7f3a")
        );
    }

    #[test]
    fn a_viewer_cant_open_the_editor() {
        let mut rt = runtime("viewer");
        tap(&mut rt, "block/b2e4");
        assert!(rt.state.editing.is_none());
    }
}

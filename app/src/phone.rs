//! Guillam for iPhone: a To-dos list that's ready to type into, your chat with
//! Guillam, and your pages to read and edit offline.
//!
//! To-dos live in a file on the phone, so adding one needs no connection and
//! no sign-in. Once signed in, [`sync`] sends what changed here, from the list
//! or on a page, and brings back the to-dos on every page, which is where the
//! server keeps them. The Spaces and page lists are kept in the same file, so
//! topics can be picked and made offline too. So are requests to the assistant,
//! which go once there's a connection, and changes to pages' text ([`pending`]).
//! Each page that's been read is kept in a file of its own, to open offline.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use rune::{
    App, AppSpec, Color, Cx, El, Haptic, Icon, Image, ImageCache, ImpactStrength,
    KeyboardDismissMode, PillStyle, RichStyle, ScrollSpec, TextEdit, TextStyle, Tx, Waker, col, el,
    row, text,
};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Dialog, DialogMetrics, Kit, Markdown, MarkdownStyle,
    NavigationPage, NavigationStack, NavigationStackState, PaletteFocus, PaletteSeed, Radius,
    TextArea, TextInput, glyphs,
};
use serde::{Deserialize, Serialize};

use crate::api::{self, Api, Page, PageSummary, SignIn, Space, Turn};
use crate::pending::{self, Change};
use crate::{Load, doc};

mod personal;

/// The scheme is the bundle ID; `bundle-ios.sh` registers it.
const REDIRECT: &str = "education.outlearn.notes:/callback";
const MARGIN: f32 = 16.0;
/// With its top line, 49 pt as UIKit's is; the icon and label sit where its do.
const TAB_BAR: f32 = 48.0;
/// The corner of a card.
const CARD: f32 = 12.0;
/// Older requests stay out of the chat until asked for: each keystroke in the
/// composer rebuilds the Markdown of those shown.
const RECENT: usize = 12;
/// How long after a sync fails to try again, while the app is open.
const RETRY: Duration = Duration::from_secs(20);
/// How long a deleted to-do can be brought back.
const NOTICE: Duration = Duration::from_secs(6);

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
    /// What it says on the server, once it's been reworded here.
    #[serde(default)]
    said: Option<String>,
    /// Deleted here, and kept out of sight until the server has heard.
    #[serde(default)]
    deleted: bool,
    /// The key it was first known by. The server's IDs can change as others
    /// come and go, and a field open on it must keep its place.
    #[serde(skip)]
    name: Option<String>,
    /// Ticked since the list was opened, so still shown, struck through.
    #[serde(skip)]
    lingers: bool,
}

impl Todo {
    /// Changed here since the server last heard.
    fn waiting(&self) -> bool {
        self.at.is_none()
            || self.changed
            || self.done != self.checked
            || self.said.is_some()
            || self.deleted
    }

    /// Tells it from every other: the server's IDs are unique only on a page.
    fn key(&self) -> String {
        match (&self.name, &self.at) {
            (Some(name), _) => name.clone(),
            (None, Some(at)) => format!("{}/{}", at.page, self.id),
            (None, None) => self.id.clone(),
        }
    }

    /// Whether the server knows it by `id`. A page kept as Markdown numbers the
    /// to-dos in a block, so one sent as `abc` comes back as `abc.0`.
    fn is(&self, id: &str) -> bool {
        self.id == id || id.strip_suffix(".0") == Some(self.id.as_str())
    }

    /// What the server has it saying, as far as the phone knows.
    fn base(&self) -> &str {
        self.said.as_deref().unwrap_or(&self.text)
    }

    /// Whether it's the one saying `words` on the server: as it was, or as
    /// changed here if the server took that but its answer was lost.
    fn says(&self, words: &str) -> bool {
        words == self.base() || words == self.text
    }
}

/// Which of the to-dos `here` each of the server's is. In a block of Markdown
/// an ID is only a place, so the words decide before it does.
fn pair(here: &[Todo], there: &[Todo]) -> Vec<Option<usize>> {
    fn block(id: &str) -> &str {
        id.split('.').next().unwrap_or(id)
    }
    let mut pairs = vec![None; there.len()];
    let mut taken = vec![false; here.len()];
    for pass in 0..3 {
        for (t, pair) in there.iter().zip(&mut pairs) {
            if pair.is_some() {
                continue;
            }
            *pair = (0..here.len()).find(|&i| {
                let h = &here[i];
                !taken[i]
                    && h.at == t.at
                    && match pass {
                        0 => h.is(&t.id) && h.says(&t.text),
                        1 => block(&h.id) == block(&t.id) && h.says(&t.text),
                        _ => h.is(&t.id),
                    }
            });
            if let Some(i) = *pair {
                taken[i] = true;
            }
        }
    }
    pairs
}

/// A page made here that the server doesn't have yet. Until then its ID is one
/// made here too, starting with [`MADE`].
#[derive(Clone, Debug, Serialize, Deserialize)]
struct NewPage {
    space: String,
    page: PageSummary,
}

const MADE: &str = "new-";

/// What a sync did, for [`merge`] to apply to the to-dos as they are by then.
#[derive(Default)]
struct Synced {
    /// The pages the server made, by the ID made here.
    made: Vec<(String, PageSummary)>,
    /// The to-dos the server took, by the ID made here.
    added: Vec<(String, Place)>,
    /// The changed to-dos as they were sent, taken or turned down: either way
    /// the server's list is right about them.
    settled: Vec<Todo>,
    /// Every to-do on the server, if it could be read.
    list: Option<Vec<Todo>>,
    /// The changes to pages' text as they were sent, now done with.
    texts: Vec<Change>,
    /// The pages that were changed or are being read, as they are after.
    pages: Vec<Page>,
    /// The title of a page whose text had changed there too.
    clashed: Option<String>,
    /// New words for a to-do that had changed on the server, so weren't kept.
    lost: Option<String>,
    error: Option<api::Error>,
}

/// What a sync has to send.
struct Outbox {
    made: Vec<NewPage>,
    texts: Vec<Change>,
    todos: Vec<Todo>,
    /// The key of a to-do that can still be brought back, so stays for now.
    held: Option<String>,
    /// The page being read, and its Space.
    reading: Option<(String, String)>,
}

/// Sends the pages and to-dos changed here, then reads the server's list.
fn sync(api: &Api, outbox: Outbox) -> Synced {
    let mut out = Synced::default();
    if let Err(e) = send(api, outbox, &mut out) {
        out.error = Some(e);
    }
    out
}

/// Makes a page. If its path is taken it's either there already, by a request
/// whose answer was lost, or it needs another path.
fn make(api: &Api, new: &NewPage) -> Result<PageSummary, api::Error> {
    let (space, page) = (&new.space, &new.page);
    let made = match api.create_page(space, &page.path, &page.title) {
        Err(refused @ api::Error::Refused(_)) => {
            let pages = api.pages(space)?;
            let Some(there) = pages.iter().find(|p| p.path == page.path) else {
                return Err(refused);
            };
            if there.title == page.title {
                return Ok(there.clone());
            }
            let taken = pages.iter().map(|p| &*p.path).collect();
            api.create_page(space, &crate::slug(&page.title, &taken, None), &page.title)?
        }
        made => made?,
    };
    Ok(PageSummary {
        id: made.id,
        path: made.path,
        title: made.title,
        ..Default::default()
    })
}

/// Sends the changes to one page's text, worked out on the page as it is now.
/// Returns it after, and whether any clashed with a change made there.
fn send_text(api: &Api, changes: &[Change]) -> Result<(Page, bool), api::Error> {
    let (space, id) = (&changes[0].space, &changes[0].page);
    let mut tries = 0;
    loop {
        let mut page = api.page(space, id)?;
        let plan = pending::plan(&mut page, changes);
        if plan.edits.is_empty() {
            return Ok((page, plan.clashed));
        }
        tries += 1;
        match api.edit(space, id, &plan.edits, None) {
            // It changed again in between.
            Err(api::Error::Conflict(_)) if tries < 3 => {}
            result => return Ok((result?, plan.clashed)),
        }
    }
}

fn send_texts(api: &Api, mut texts: Vec<Change>, out: &mut Synced) -> Result<(), api::Error> {
    while let Some(first) = texts.first() {
        let id = first.page.clone();
        let (here, others): (Vec<_>, Vec<_>) = texts.into_iter().partition(|c| c.page == id);
        texts = others;
        // Its page couldn't be made, so it waits too.
        if id.starts_with(MADE) {
            continue;
        }
        match send_text(api, &here) {
            Ok((page, clashed)) => {
                if clashed {
                    out.clashed = Some(page.title.clone());
                }
                out.texts.extend(here);
                out.pages.push(page);
            }
            // The words stay on the phone; the others still go. What was
            // deleted here is gone there, or out of reach.
            Err(e @ api::Error::Refused(_)) => {
                let gone = here.into_iter().filter(|c| c.now.is_none());
                out.texts.extend(gone);
                out.error = Some(e);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

/// Brings the changes to pages' text up to date with a sync, keeping what was
/// typed while it ran.
fn merge_texts(texts: &mut Vec<Change>, sent: &[Change], pages: &[Page]) {
    texts.retain_mut(|change| {
        if sent.contains(change) {
            return false;
        }
        let same = |s: &&Change| s.page == change.page && s.block == change.block;
        let Some(sent) = sent.iter().find(same) else {
            return true;
        };
        // Changed again since: what was sent is what the server has now.
        if let Some(page) = pages.iter().find(|p| p.id == change.page) {
            let find = |id: &str| page.blocks.iter().find(|b| b.id == id);
            let there = find(&sent.copy).or_else(|| find(&sent.block));
            if let Some(there) = there {
                change.block = there.id.clone();
            }
            change.was = there.cloned();
            change.copy = api::todo_id();
        }
        true
    });
}

fn send(api: &Api, outbox: Outbox, out: &mut Synced) -> Result<(), api::Error> {
    let Outbox {
        made,
        mut texts,
        mut todos,
        held,
        mut reading,
    } = outbox;
    for new in &made {
        let page = match make(api, new) {
            Ok(page) => page,
            // It stays on the phone; the others still go.
            Err(e @ api::Error::Refused(_)) => {
                out.error = Some(e);
                continue;
            }
            Err(e) => return Err(e),
        };
        for topic in todos.iter_mut().filter_map(|t| t.topic.as_mut()) {
            if topic.page == new.page.id {
                topic.page = page.id.clone();
            }
        }
        for change in texts.iter_mut().filter(|c| c.page == new.page.id) {
            change.page = page.id.clone();
        }
        if let Some((_, id)) = &mut reading
            && *id == new.page.id
        {
            *id = page.id.clone();
        }
        out.made.push((new.page.id.clone(), page));
    }
    send_texts(api, texts, out)?;
    for todo in todos.iter_mut().filter(|t| t.at.is_none() && !t.deleted) {
        // Its page couldn't be made, so it waits too.
        if todo
            .topic
            .as_ref()
            .is_some_and(|t| t.page.starts_with(MADE))
        {
            continue;
        }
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
    // One deleted before the phone heard whether it was added.
    for todo in todos.iter_mut().filter(|t| t.at.is_none() && t.deleted) {
        match list.iter().find(|there| todo.is(&there.id)) {
            Some(there) => {
                let at = there.at.clone().expect("the server's have a place");
                out.added.push((todo.id.clone(), at.clone()));
                todo.at = Some(at);
            }
            None if held.as_ref() != Some(&todo.key()) => out.settled.push(todo.clone()),
            None => {}
        }
    }
    let waiting = |t: &Todo| t.at.is_some() && t.waiting() && held.as_ref() != Some(&t.key());
    let pairs = pair(&todos, &list);
    let mut deleted = false;
    // From the end, as deleting one from a block of Markdown renumbers the
    // ones after it.
    for (there, todo) in list.iter_mut().zip(&pairs).rev() {
        let Some(todo) = todo.map(|i| &todos[i]) else {
            continue;
        };
        // One that says something else now is left as it is there.
        if !waiting(todo) || !todo.says(&there.text) {
            continue;
        }
        let at = there.at.as_ref().expect("the server's have a place");
        let words = (there.text != todo.text).then_some(&*todo.text);
        let sent = if todo.deleted {
            api.delete_todo(&at.space, &at.page, &there.id, &there.text)
        } else if there.checked != todo.done || words.is_some() {
            let (id, done) = (&there.id, todo.done);
            api.set_todo(&at.space, &at.page, id, done, &there.text, words)
        } else {
            Ok(())
        };
        match sent {
            Ok(()) if todo.deleted => deleted = true,
            Ok(()) => {
                there.checked = todo.done;
                there.done = todo.done;
                there.text = todo.text.clone();
            }
            Err(api::Error::Conflict(_)) => {}
            Err(e @ api::Error::Refused(_)) => out.error = Some(e),
            Err(e) => {
                out.list = Some(list);
                return Err(e);
            }
        }
    }
    for (i, todo) in todos.iter().enumerate().filter(|(_, t)| waiting(t)) {
        let there = pairs.iter().position(|p| *p == Some(i)).map(|t| &list[t]);
        let kept = there.is_some_and(|t| t.text == todo.text);
        if todo.said.is_some() && !todo.deleted && !kept {
            out.lost = Some(todo.text.clone());
        }
        out.settled.push(todo.clone());
    }
    if deleted {
        list = server_todos(api.todos()?);
    }
    out.list = Some(list);
    if let Some((space, page)) = reading.filter(|(_, page)| !page.starts_with(MADE)) {
        out.pages.extend(api.page(&space, &page));
    }
    Ok(())
}

/// What's typed, as the server keeps it: ticking says what it expects there.
fn words(typed: &str) -> String {
    typed.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn blank_page(id: &str, title: String) -> Page {
    Page {
        id: id.to_owned(),
        path: String::new(),
        title,
        tags: Vec::new(),
        updated_at: String::new(),
        updated_by: None,
        format: "rich".into(),
        blocks: Vec::new(),
        todos: Vec::new(),
    }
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
                ..Todo::default()
            }));
        }
    }
    todos
}

/// Brings the to-dos up to date with a sync, keeping what was changed here
/// while it ran.
fn merge(todos: &mut Vec<Todo>, synced: Synced) {
    for (id, place) in synced.added {
        if let Some(todo) = todos.iter_mut().find(|t| t.at.is_none() && t.id == id) {
            // Its key was its ID until now.
            todo.name = Some(todo.key());
            todo.at = Some(place);
        }
    }
    let Some(list) = synced.list else {
        return;
    };
    let sent = |todo: &Todo| synced.settled.iter().find(|s| s.key() == todo.key());
    let settled = |todo: &Todo| {
        sent(todo)
            .is_some_and(|s| (s.done, &s.text, s.deleted) == (todo.done, &todo.text, todo.deleted))
    };
    // One reworded again since says there what it said when it was sent.
    for todo in todos.iter_mut() {
        if let Some(sent) = sent(todo)
            && sent.said.is_some()
            && sent.text != todo.text
        {
            todo.said = Some(sent.text.clone());
        }
    }
    let mut merged: Vec<Todo> = Vec::new();
    let pairs = pair(todos, &list);
    for (mut there, here) in list.into_iter().zip(pairs) {
        if let Some(here) = here.map(|i| &todos[i]) {
            if here.waiting() && !settled(here) && here.says(&there.text) {
                there.done = here.done;
                there.deleted = here.deleted;
                there.changed = true;
                if there.text != here.text {
                    there.said = Some(std::mem::replace(&mut there.text, here.text.clone()));
                }
            }
            there.lingers = here.lingers && there.done;
            there.name = Some(here.key());
        }
        // A place in a block can pass to another to-do; a key can't.
        while merged.iter().any(|t| t.key() == there.key()) {
            there.name = Some(format!("{}+", there.key()));
        }
        if !there.done || there.lingers || there.waiting() {
            merged.push(there);
        }
    }
    let unsent = |t: &Todo| t.at.is_none() && !(t.deleted && settled(t));
    merged.extend(todos.iter().filter(|t| unsent(t)).cloned());
    *todos = merged;
}

/// A request to the assistant.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Ask {
    /// Made here, so the server can tell a resend from a second request.
    id: String,
    text: String,
    /// When the server got it; empty until its history says.
    #[serde(default)]
    at: String,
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

#[derive(Clone, Serialize, Deserialize)]
struct SpacePages {
    space: Space,
    pages: Vec<PageSummary>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Account {
    server: String,
    email: String,
}

/// Only outstanding work survives sign-out, never the account's history or
/// pages. None is a separate queue for signed-out captures and old installs.
#[derive(Serialize, Deserialize)]
struct Queue {
    owner: Option<Account>,
    todos: Vec<Todo>,
    asks: Vec<Ask>,
    made: Vec<NewPage>,
    #[serde(default)]
    texts: Vec<Change>,
}

/// What the phone keeps.
#[derive(Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    owner: Option<Account>,
    #[serde(default)]
    parked: Vec<Queue>,
    todos: Vec<Todo>,
    spaces: Vec<SpacePages>,
    /// Oldest first.
    #[serde(default)]
    asks: Vec<Ask>,
    /// The pages made here that the server doesn't have yet. They're in
    /// `spaces` as well.
    #[serde(default)]
    made: Vec<NewPage>,
    /// The changes to pages' text the server doesn't have yet.
    #[serde(default)]
    texts: Vec<Change>,
    /// The topics whose to-dos are hidden, by page.
    #[serde(default)]
    folded: HashSet<String>,
}

impl Store {
    fn switch(&mut self, owner: Option<Account>) {
        if self.owner.is_some() && self.owner == owner {
            return;
        }
        self.spaces.clear();
        self.folded.clear();
        self.todos.retain(Todo::waiting);
        self.asks.retain(|a| a.waiting() || a.turn.is_none());
        if !(self.todos.is_empty()
            && self.asks.is_empty()
            && self.made.is_empty()
            && self.texts.is_empty())
        {
            self.parked.push(Queue {
                owner: self.owner.take(),
                todos: std::mem::take(&mut self.todos),
                asks: std::mem::take(&mut self.asks),
                made: std::mem::take(&mut self.made),
                texts: std::mem::take(&mut self.texts),
            });
        }
        self.take_queue(&owner);
        self.owner = owner;
    }

    fn take_queue(&mut self, owner: &Option<Account>) {
        if let Some(i) = self.parked.iter().position(|q| &q.owner == owner) {
            let pending = self.parked.remove(i);
            // The first pull can beat the confirmation dialog. Pending edits
            // take precedence, but don't resend a request already answered.
            self.todos
                .retain(|t| !pending.todos.iter().any(|p| p.key() == t.key()));
            self.todos.extend(pending.todos);
            for ask in pending.asks {
                if !self.asks.iter().any(|a| a.id == ask.id) {
                    self.asks.push(ask);
                }
            }
            self.made.extend(pending.made);
            self.texts.extend(pending.texts);
        }
    }

    fn unowned(&self) -> Option<&Queue> {
        self.parked.iter().find(|q| q.owner.is_none())
    }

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

/// What the open field is for.
#[derive(Clone, Debug, PartialEq)]
enum Entry {
    /// A new to-do, on a page or on the To-dos page.
    Add(Option<Topic>),
    /// A to-do's words, by its key.
    Reword(String),
    /// The name of a new page in a Space.
    Name(String),
    /// Text on a page.
    Text(Spot),
}

/// Where text is typed on a page.
#[derive(Clone, Debug, PartialEq)]
struct Spot {
    space: String,
    page: String,
    /// The block being changed, as it was when the field opened, or `None` for
    /// a new one.
    was: Option<api::Block>,
    /// The block before it. `None` is the top of the page.
    after: Option<String>,
}

/// The field open in a list or on a page. The one that's always at the top of
/// the to-dos isn't one of these.
struct Field {
    /// Tells it from the ones before it, whose focus may go after it opens.
    n: u64,
    entry: Entry,
    /// Opened on a tab's first screen. That one stays drawn under the screens
    /// over it, so must know the field isn't its own.
    root: bool,
    edit: TextEdit,
}

impl Field {
    fn key(&self) -> String {
        format!("field/{}", self.n)
    }

    /// The row it's in, to scroll all of it into view.
    fn row(&self) -> String {
        format!("field-row/{}", self.n)
    }
}

/// A line above the tabs that goes after a while.
struct Notice {
    n: u64,
    text: String,
    undo: Option<Undo>,
}

/// What was deleted, to bring back.
enum Undo {
    /// A to-do, by its key.
    Todo(String),
    /// A page's text, and the change there was to it before.
    Text {
        page: String,
        block: String,
        before: Option<Change>,
    },
}

impl Undo {
    fn todo(&self) -> Option<&String> {
        match self {
            Undo::Todo(key) => Some(key),
            Undo::Text { .. } => None,
        }
    }
}

enum Session {
    /// Looking for a saved session.
    Starting,
    SigningOut,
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
    SignedOut,
    Identity(Arc<Api>, Result<api::Me, api::Error>),
    Spaces(Arc<Api>, Result<Vec<SpacePages>, api::Error>),
    /// A finished sync, and the session it was for.
    Synced(Arc<Api>, Synced),
    /// Time to try sending the to-dos again.
    Retry,
    Page(Arc<Api>, String, Result<Page, api::Error>),
    /// A [`Notice`] has shown long enough.
    NoticeOver(u64),
    /// The answer to a request, by its ID, and the session it was for.
    Answered(Arc<Api>, String, Result<Turn, api::Error>),
    /// A request with its changes taken back.
    Undone(Arc<Api>, String, Result<Turn, api::Error>),
    Personal(Arc<Api>, u64, Result<api::Personal, api::Error>),
    /// An image's bytes, by its source as written (`att:<id>`).
    Image(Arc<Api>, String, Vec<u8>),
}

struct State {
    session: Session,
    /// The Keychain restores credentials, not the email. Never post before /me.
    verified: bool,
    identifying: bool,
    attaching: bool,
    personal: personal::Desk,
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
    field: Option<Field>,
    notice: Option<Notice>,
    /// How many fields and notices there have been.
    count: u64,
    /// The server's IDs for the pages made here, which a screen may still be
    /// showing by the ID made here.
    real: HashMap<String, String>,
    /// Stands in for a field that has closed.
    scratch: TextEdit,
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
        verified: false,
        identifying: false,
        attaching: false,
        personal: personal::Desk::default(),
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
        field: None,
        notice: None,
        count: 0,
        real: HashMap::new(),
        scratch: TextEdit::default(),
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

    /// Adds what's typed at the top of the list, and returns the new to-do's
    /// key. It stays in the field if it couldn't be saved.
    fn add(&mut self) -> Option<String> {
        let key = self.add_to(&words(&self.draft.text), self.topic.clone())?;
        self.draft = TextEdit::default();
        self.draft.focused = true;
        Some(key)
    }

    fn add_to(&mut self, text: &str, topic: Option<Topic>) -> Option<String> {
        if text.is_empty() {
            return None;
        }
        if let Some(topic) = &topic {
            self.store.folded.remove(&topic.page);
        }
        self.store.todos.push(Todo {
            id: api::todo_id(),
            text: text.to_owned(),
            topic,
            ..Todo::default()
        });
        if self.save() {
            self.sync();
            self.store.todos.last().map(Todo::key)
        } else {
            self.store.todos.pop();
            None
        }
    }

    /// Changes a to-do, unless that can't be saved.
    fn change(&mut self, key: &str, change: impl FnOnce(&mut Todo)) -> bool {
        let Some(i) = self.store.todos.iter().position(|t| t.key() == key) else {
            return false;
        };
        let before = self.store.todos[i].clone();
        change(&mut self.store.todos[i]);
        let saved = self.save();
        if saved {
            self.sync();
        } else {
            self.store.todos[i] = before;
        }
        saved
    }

    /// The list leaves out what's ticked, so a to-do on a page joins it before
    /// it changes.
    fn hold(&mut self, todo: &Todo) {
        if !self.store.todos.iter().any(|t| t.key() == todo.key()) {
            self.store.todos.push(todo.clone());
        }
    }

    fn toggle(&mut self, key: &str) {
        self.change(key, |todo| {
            todo.done = !todo.done;
            todo.changed = true;
            todo.lingers = todo.done;
        });
    }

    /// Deletes a to-do. The server hears once it can't be brought back.
    fn delete(&mut self, key: &str) -> bool {
        let Some(todo) = self.store.todos.iter().find(|t| t.key() == key) else {
            return false;
        };
        let text = format!("Deleted “{}”", todo.text);
        // Before the change, whose sync would send it.
        let before = self.notice.take();
        self.notify(text, Some(Undo::Todo(key.to_owned())));
        let saved = self.change(key, |todo| todo.deleted = true);
        if !saved {
            self.notice = before;
        }
        saved
    }

    fn undelete(&mut self) {
        match self.notice.take().and_then(|n| n.undo) {
            Some(Undo::Todo(key)) => {
                self.change(&key, |todo| todo.deleted = false);
            }
            Some(Undo::Text {
                page,
                block,
                before,
            }) => {
                let page = self.real(&page).to_owned();
                let texts = &mut self.store.texts;
                let last = texts
                    .iter()
                    .rposition(|c| c.page == page && c.block == block);
                if let Some(last) = last {
                    texts.remove(last);
                }
                texts.extend(before.map(|c| Change { page, ..c }));
                self.save();
                self.sync();
            }
            None => {}
        }
    }

    /// A page with what was changed here, as last read.
    fn shown(&self, page: &str) -> Option<Page> {
        let Some(Load::Ready(read)) = self.opened.get(page) else {
            return None;
        };
        let mut shown = read.clone();
        let changes = self.store.texts.iter().filter(|c| c.page == page);
        pending::plan(&mut shown, changes);
        Some(shown)
    }

    /// Saves what's typed on a page, or deletes the block if that's nothing.
    /// Returns the last block written, if any was, or `Err` if it couldn't be
    /// saved.
    fn write(&mut self, spot: &Spot, edit: &TextEdit) -> Result<Option<String>, ()> {
        let Some(page) = self.shown(&spot.page) else {
            return Err(());
        };
        // The page may have been converted since the field opened.
        let rich = spot
            .was
            .as_ref()
            .map_or(page.is_rich(), |was| !was.kind().is_empty());
        let mut blocks = doc::typed(edit, rich);
        let same = match &spot.was {
            Some(was) => doc::typed(&doc::block_editor(Some(was), rich), rich) == blocks,
            None => blocks.is_empty(),
        };
        if same {
            return Ok(None);
        }
        let before = self.store.texts.clone();
        let mut after = spot.after.clone();
        // Shown before the sync, which would send the change otherwise.
        let mut notice = None;
        if let Some(was) = &spot.was {
            let now = (!blocks.is_empty()).then(|| blocks.remove(0));
            let texts = &mut self.store.texts;
            // The change that put these words there. One whose words are
            // elsewhere on the page, as the block changed there too, stays.
            let found = texts.iter().rposition(|c| {
                c.page == spot.page
                    && (c.copy == was.id || (c.block == was.id && c.now.as_ref() == Some(was)))
            });
            let old = found.map(|i| texts[i].clone());
            let block = old.as_ref().map_or(&was.id, |c| &c.block).clone();
            if now.is_none() {
                let words = words(&doc::block_editor(Some(was), rich).text);
                let undo = Undo::Text {
                    page: spot.page.clone(),
                    block: block.clone(),
                    before: old,
                };
                notice = Some((format!("Deleted “{words}”"), undo));
            }
            let now = now.map(|b| api::Block {
                id: block.clone(),
                ..b
            });
            match found {
                Some(i) => texts[i].now = now,
                None => texts.push(Change {
                    space: spot.space.clone(),
                    page: spot.page.clone(),
                    block,
                    after: after.clone(),
                    was: Some(was.clone()),
                    now,
                    copy: api::todo_id(),
                }),
            }
            after = Some(was.id.clone());
        }
        // Lines pasted in become blocks of their own.
        for now in blocks {
            let id = api::todo_id();
            self.store.texts.push(Change {
                space: spot.space.clone(),
                page: spot.page.clone(),
                block: id.clone(),
                after,
                was: None,
                now: Some(api::Block {
                    id: id.clone(),
                    ..now
                }),
                copy: api::todo_id(),
            });
            after = Some(id);
        }
        if !self.save() {
            self.store.texts = before;
            return Err(());
        }
        if let Some((text, undo)) = notice {
            self.notify(text, Some(undo));
        }
        self.sync();
        Ok(after)
    }

    /// How many changes the server hasn't got.
    fn waiting(&self) -> usize {
        let todos = self.store.todos.iter().filter(|t| t.waiting()).count();
        todos + self.store.made.len() + self.texts_waiting()
    }

    fn texts_waiting(&self) -> usize {
        // One added and deleted again is nothing to send.
        let counts = |c: &&Change| c.was.is_some() || c.now.is_some();
        self.store.texts.iter().filter(counts).count()
    }

    /// Where a page that's been read is kept.
    fn page_file(&self, id: &str) -> Option<PathBuf> {
        let safe = |c: char| c.is_ascii_alphanumeric() || c == '_';
        let pages = self.path.as_ref()?.with_file_name("pages");
        id.chars()
            .all(safe)
            .then(|| pages.join(format!("{id}.json")))
    }

    /// Takes a page as the server has it, unless a later one came first.
    fn put_page(&mut self, page: Page) {
        if let Some(Load::Ready(had)) = self.opened.get(&page.id)
            && had.updated_at > page.updated_at
        {
            return;
        }
        if let Some(file) = self.page_file(&page.id)
            && let Ok(bytes) = serde_json::to_vec(&page)
        {
            // Without it the page only needs a connection to open.
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir).ok();
            }
            let next = file.with_extension("next");
            if std::fs::write(&next, bytes).is_ok() {
                std::fs::rename(next, file).ok();
            }
        }
        self.load_images(&page);
        self.opened.insert(page.id.clone(), Load::Ready(page));
    }

    fn kept_page(&self, id: &str) -> Option<Page> {
        let bytes = std::fs::read(self.page_file(id)?).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn notify(&mut self, text: String, undo: Option<Undo>) {
        self.count += 1;
        let n = self.count;
        self.notice = Some(Notice { n, text, undo });
        self.spawn(move || {
            std::thread::sleep(NOTICE);
            Msg::NoticeOver(n)
        });
    }

    /// What a field starts with.
    fn edit_for(&self, entry: &Entry) -> Option<TextEdit> {
        let mut edit = match entry {
            Entry::Reword(key) => {
                let todo = self.store.todos.iter().find(|t| t.key() == *key)?;
                TextEdit::new(todo.text.clone())
            }
            Entry::Text(spot) => {
                let rich = self.shown(&spot.page)?.is_rich();
                doc::block_editor(spot.was.as_ref(), rich)
            }
            _ => TextEdit::default(),
        };
        edit.focused = true;
        Some(edit)
    }

    /// Opens a field, saving the one that was.
    fn begin(&mut self, entry: Entry, tx: &mut Tx) {
        self.commit(false, tx);
        // It couldn't be saved, so what's typed stays there.
        if self.field.is_some() {
            return;
        }
        let Some(edit) = self.edit_for(&entry) else {
            return;
        };
        self.count += 1;
        let field = Field {
            n: self.count,
            entry,
            root: self.at_root(),
            edit,
        };
        tx.focus(field.key(), false);
        tx.scroll_into_view(field.row());
        self.field = Some(field);
    }

    /// Saves what's in the open field and closes it. After `more`, which is
    /// Return, a field that adds stays for the next one.
    fn commit(&mut self, more: bool, tx: &mut Tx) {
        let Some(field) = self.field.take() else {
            return;
        };
        let text = words(&field.edit.text);
        let next = match &field.entry {
            Entry::Add(_) if text.is_empty() => None,
            Entry::Add(topic) => {
                if self.add_to(&text, topic.clone()).is_none() {
                    self.field = Some(field);
                    return;
                }
                more.then(|| field.entry.clone())
            }
            Entry::Reword(key) => {
                let now = self.store.todos.iter().find(|t| t.key() == *key);
                let same = now.is_none_or(|t| t.text == text);
                let saved = same
                    || if text.is_empty() {
                        self.delete(key)
                    } else {
                        self.change(key, |todo| {
                            let before = std::mem::replace(&mut todo.text, text);
                            todo.said.get_or_insert(before);
                        })
                    };
                if !saved {
                    self.field = Some(field);
                    return;
                }
                None
            }
            Entry::Text(spot) => match self.write(spot, &field.edit) {
                Ok(last) => last.filter(|_| more && spot.was.is_none()).map(|last| {
                    Entry::Text(Spot {
                        after: Some(last),
                        ..spot.clone()
                    })
                }),
                Err(()) => {
                    self.field = Some(field);
                    return;
                }
            },
            Entry::Name(_) if text.is_empty() => None,
            Entry::Name(space) => {
                let Some(topic) = self.make_page(space, &text) else {
                    self.field = Some(field);
                    return;
                };
                if self.tab == Tab::Pages {
                    self.open_page(topic.space, topic.page, tx);
                    None
                } else if self.todos.top() == &Screen::Topics {
                    self.topic = Some(topic);
                    NavigationStack::pop(&mut self.todos, tx);
                    return;
                } else {
                    more.then_some(Entry::Add(Some(topic)))
                }
            }
        };
        match next {
            // The same field, so the keyboard stays up.
            Some(entry) => {
                let edit = self.edit_for(&entry).unwrap_or_default();
                let field = Field {
                    n: field.n,
                    entry,
                    root: field.root,
                    edit,
                };
                tx.focus(field.key(), false);
                tx.scroll_into_view(field.row());
                self.field = Some(field);
            }
            None if more => tx.blur(),
            None => {}
        }
    }

    /// Makes a page at the top of a Space, or finds the one there by that name.
    fn make_page(&mut self, space: &str, title: &str) -> Option<Topic> {
        let title: String = title.chars().take(200).collect();
        let entry = self.store.spaces.iter().find(|e| e.space.id == space)?;
        let topic = |page: &PageSummary| Topic {
            space: space.to_owned(),
            page: page.id.clone(),
            title: page.title.clone(),
        };
        let same = |p: &&PageSummary| {
            depth(p) == 0 && p.title.trim().to_lowercase() == title.to_lowercase()
        };
        if let Some(page) = entry.pages.iter().find(same) {
            return Some(topic(page));
        }
        let taken = entry.pages.iter().map(|p| &*p.path).collect();
        let page = PageSummary {
            id: format!("{MADE}{}", api::todo_id()),
            path: crate::slug(&title, &taken, None),
            title,
            ..Default::default()
        };
        let made = topic(&page);
        let space = space.to_owned();
        self.store.made.push(NewPage { space, page });
        self.show_made();
        if !self.save() {
            self.store.made.pop();
            self.forget_page(&made.page);
            return None;
        }
        self.sync();
        Some(made)
    }

    /// Puts the pages the server doesn't have yet among the ones it does.
    fn show_made(&mut self) {
        for NewPage { space, page } in &self.store.made {
            if let Some(entry) = self.store.spaces.iter_mut().find(|e| e.space.id == *space)
                && !entry.pages.iter().any(|p| p.id == page.id)
            {
                let at = entry.pages.partition_point(|p| p.path < page.path);
                entry.pages.insert(at, page.clone());
            }
        }
    }

    fn forget_page(&mut self, id: &str) {
        for entry in &mut self.store.spaces {
            entry.pages.retain(|p| p.id != id);
        }
    }

    /// The server has made a page: everything here that names it follows.
    fn made(&mut self, id: String, page: PageSummary) {
        let Some(i) = self.store.made.iter().position(|m| m.page.id == id) else {
            return;
        };
        let space = self.store.made.remove(i).space;
        self.forget_page(&page.id);
        for entry in self.store.spaces.iter_mut().filter(|e| e.space.id == space) {
            for p in entry.pages.iter_mut().filter(|p| p.id == id) {
                *p = page.clone();
            }
        }
        for change in self.store.texts.iter_mut().filter(|c| c.page == id) {
            change.page = page.id.clone();
        }
        if let Some(Field {
            entry: Entry::Text(spot),
            ..
        }) = &mut self.field
            && spot.page == id
        {
            spot.page = page.id.clone();
        }
        let topics = self.store.todos.iter_mut().filter_map(|t| t.topic.as_mut());
        let field = self.field.as_mut().and_then(|f| match &mut f.entry {
            Entry::Add(topic) => topic.as_mut(),
            _ => None,
        });
        for topic in topics.chain(&mut self.topic).chain(field) {
            if topic.page == id {
                topic.page = page.id.clone();
            }
        }
        if self.store.folded.remove(&id) {
            self.store.folded.insert(page.id.clone());
        }
        if let Some(opened) = self.opened.remove(&id) {
            self.opened.insert(page.id.clone(), opened);
        }
        self.real.insert(id, page.id);
    }

    /// A page's ID on the server, if it has one by now.
    fn real<'a>(&'a self, page: &'a str) -> &'a str {
        self.real.get(page).map_or(page, String::as_str)
    }

    fn at_root(&self) -> bool {
        match self.tab {
            Tab::Todos => self.todos.depth() == 1,
            Tab::Pages => self.pages.depth() == 1,
            Tab::Ask => true,
        }
    }

    /// The page on screen, and its Space.
    fn reading(&self) -> Option<(String, String)> {
        let top = match self.tab {
            Tab::Todos => self.todos.top(),
            Tab::Pages => self.pages.top(),
            Tab::Ask => return None,
        };
        match top {
            Screen::Page { space, page } => Some((space.clone(), self.real(page).to_owned())),
            _ => None,
        }
    }

    /// Whether this person may change a Space's pages.
    fn can_edit(&self, space: &str) -> bool {
        let entry = self.store.spaces.iter().find(|e| e.space.id == space);
        entry.is_none_or(|e| e.space.role != "viewer")
    }

    /// Where a to-do added on a page goes: `None` for the To-dos page.
    fn topic_of(&self, space: &str, page: &str) -> Option<Topic> {
        let entry = self.store.spaces.iter().find(|e| e.space.id == space);
        let found = entry.and_then(|e| Some((e, e.pages.iter().find(|p| p.id == page)?)));
        if found.is_some_and(|(e, p)| is_inbox(&e.space.kind, &p.path)) {
            return None;
        }
        Some(Topic {
            space: space.to_owned(),
            page: page.to_owned(),
            title: page_title(self, space, page),
        })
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
        let Some(api) = self.api() else {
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
        let undo = self.notice.as_ref().and_then(|n| n.undo.as_ref());
        let free = |c: &&Change| {
            !matches!(undo, Some(Undo::Text { page, block, .. })
                if self.real(page) == c.page && *block == c.block)
        };
        let outbox = Outbox {
            made: self.store.made.clone(),
            texts: self.store.texts.iter().filter(free).cloned().collect(),
            todos: self.store.todos.clone(),
            held: undo.and_then(Undo::todo).cloned(),
            reading: self.reading(),
        };
        self.spawn(move || {
            let synced = sync(&api, outbox);
            Msg::Synced(api, synced)
        });
    }

    fn synced(&mut self, mut synced: Synced) {
        self.syncing = false;
        let again = std::mem::take(&mut self.sync_again);
        let changed = !synced.settled.is_empty() || !synced.added.is_empty();
        self.sync_error = synced.error.as_ref().map(ToString::to_string);
        let signed_out = synced.error == Some(api::Error::SignedOut);
        // What the server refused once it would refuse again.
        let retry = !matches!(synced.error, None | Some(api::Error::Refused(_)));
        let made = std::mem::take(&mut synced.made);
        let new_pages = !made.is_empty();
        for (id, page) in made {
            self.made(id, page);
        }
        merge_texts(&mut self.store.texts, &synced.texts, &synced.pages);
        for page in std::mem::take(&mut synced.pages) {
            self.put_page(page);
        }
        if let Some(title) = synced.clashed.take()
            && self.notice.is_none()
        {
            self.notify(format!("Also changed elsewhere, so check “{title}”"), None);
        }
        // It never takes the place of an Undo.
        if let Some(text) = synced.lost.take()
            && self.notice.is_none()
        {
            self.notify(format!("Changed elsewhere, so not saved: “{text}”"), None);
        }
        merge(&mut self.store.todos, synced);
        self.save();
        // The server can be reached again, so the page lists can too.
        let back = !retry && self.pages_error.take().is_some();
        if new_pages || back {
            self.refresh();
        }
        if signed_out {
            return self.failed(api::Error::SignedOut);
        }
        if changed {
            self.refresh_personal();
        }
        if again {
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
        self.store.asks.push(Ask {
            id: api::todo_id(),
            text,
            at: String::new(),
            turn: None,
            error: None,
        });
        if self.save() {
            self.ask = TextEdit::default();
            self.send_ask();
        } else {
            self.store.asks.pop();
        }
    }

    /// Takes a request the server wouldn't accept back to the composer, above
    /// anything typed since.
    fn recall_ask(&mut self, id: &str, tx: &mut Tx) {
        let Some(at) = self
            .store
            .asks
            .iter()
            .position(|a| a.id == id && a.turn.is_none() && a.error.is_some())
        else {
            return;
        };
        let ask = self.store.asks.remove(at);
        if !self.save() {
            self.store.asks.insert(at, ask);
            return;
        }
        let since = self.ask.text.trim();
        let text = if since.is_empty() {
            ask.text
        } else {
            format!("{}\n\n{since}", ask.text)
        };
        self.ask = crate::focused(&text);
        tx.focus("ask", false);
    }

    /// Sends the first request waiting, or asks how it went if the server has
    /// it, one at a time.
    fn send_ask(&mut self) {
        let Some(api) = self.api() else {
            return;
        };
        if self.asking || self.path.is_none() || self.error.is_some() {
            return;
        }
        let Some(ask) = self.store.asks.iter().find(|a| a.waiting()).cloned() else {
            return;
        };
        self.asking = true;
        self.spawn(move || {
            let result = match ask.turn {
                None => api.ask(&ask.id, &ask.text),
                Some(_) => api.turn(&ask.id),
            };
            Msg::Answered(api, ask.id, result)
        });
    }

    fn answered_ask(&mut self, id: &str, result: Result<Turn, api::Error>) {
        self.asking = false;
        self.ask_error = None;
        let ask = self.store.asks.iter_mut().find(|a| a.id == id);
        match result {
            Ok(turn) => {
                let finished = turn.status != "running";
                let changed = finished && !turn.changes.is_empty();
                // History may have delivered the answer before this poll.
                if let Some(ask) = ask.filter(|a| a.waiting()) {
                    ask.turn = Some(turn);
                }
                self.save();
                if finished {
                    self.refresh_personal();
                }
                if changed {
                    self.changed_there();
                }
            }
            Err(api::Error::Refused(reason)) if reason.contains("sign in again") => {
                // An older OAuth grant can still sync to-dos. Keep this
                // request pending for the same account's new grant.
                self.ask_error = Some(reason);
                return;
            }
            Err(error @ (api::Error::Refused(_) | api::Error::Conflict(_))) => {
                if let Some(ask) = ask.filter(|a| a.waiting()) {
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
        let Some(api) = self.api() else {
            return;
        };
        if self.undoing.is_some() {
            return;
        }
        self.undoing = Some(id.clone());
        self.spawn(move || {
            let result = api.undo(&id);
            Msg::Undone(api, id, result)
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
        } else {
            // As on any iPhone app, the tab that's showing goes back to its start.
            self.todos.pop_to_root();
            self.pages.pop_to_root();
        }
        if tab == Tab::Todos {
            self.sync();
        }
        if tab == Tab::Pages {
            self.refresh();
        }
        if tab == Tab::Ask {
            self.refresh_personal();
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
                SignIn::begin(&server, "Guillam for iPhone", REDIRECT)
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

    fn api(&self) -> Option<Arc<Api>> {
        let Session::SignedIn(api) = &self.session else {
            return None;
        };
        (self.verified && self.store.owner.as_ref()?.server == api.server).then(|| api.clone())
    }

    fn reconnect(&mut self) {
        let Session::SignedIn(api) = &self.session else {
            return;
        };
        if !self.verified {
            if !self.identifying {
                self.identifying = true;
                let api = api.clone();
                self.spawn(move || {
                    let me = api.me();
                    Msg::Identity(api, me)
                });
            }
            return;
        }
        self.refresh();
        self.sync();
        self.refresh_personal();
        self.send_ask();
    }

    /// Clear private views as well as storage, including after session expiry.
    fn switch(&mut self, owner: Option<Account>) {
        if self.store.owner.is_some() {
            self.ask = TextEdit::default();
            self.draft = TextEdit::default();
        }
        self.store.switch(owner);
        self.verified = false;
        self.identifying = false;
        self.attaching = false;
        self.leaving = false;
        self.personal = personal::Desk::default();
        self.syncing = false;
        self.sync_again = false;
        self.asking = false;
        self.undoing = None;
        if let Some(path) = &self.path {
            std::fs::remove_dir_all(path.with_file_name("pages")).ok();
        }
        self.sync_error = None;
        self.ask_error = None;
        self.pages_error = None;
        self.real.clear();
        self.opened.clear();
        self.images.clear();
        self.todos = NavigationStackState::new(Screen::Todos);
        self.pages = NavigationStackState::new(Screen::Pages);
        self.field = None;
        self.notice = None;
        self.topic = None;
        self.save();
    }

    fn sign_out(&mut self) {
        self.session = Session::SigningOut;
        self.switch(None);
        self.spawn(|| {
            Api::sign_out();
            Msg::SignedOut
        });
    }

    /// Loads the Spaces and their pages again, keeping the last ones shown.
    fn refresh(&self) {
        if let Some(api) = self.api() {
            self.spawn(move || {
                let result = api.spaces().and_then(|spaces| {
                    spaces
                        .into_iter()
                        .map(|space| {
                            let pages = api.pages(&space.id)?;
                            Ok(SpacePages { space, pages })
                        })
                        .collect()
                });
                Msg::Spaces(api, result)
            });
        }
    }

    fn open_page(&mut self, space: String, page: String, tx: &mut Tx) {
        // A restored session may be offline before /me can respond. Open its
        // cached pages, but keep every network operation behind verification.
        if self.store.owner.is_none() || !matches!(self.session, Session::SignedIn(_)) {
            return;
        }
        let page = self.real(&page).to_owned();
        if page.starts_with(MADE) {
            // There's nothing on it but what was added here.
            let title = page_title(self, &space, &page);
            let blank = blank_page(&page, title);
            self.opened.insert(page.clone(), Load::Ready(blank));
        } else {
            if !matches!(self.opened.get(&page), Some(Load::Ready(_))) {
                let kept = self.kept_page(&page);
                let load = match kept {
                    Some(page) => Load::Ready(page),
                    None if !self.verified => Load::Failed("Connect to open this page.".into()),
                    None => Load::Loading,
                };
                self.opened.insert(page.clone(), load);
            }
            if let Some(api) = self.api() {
                let (sp, pg) = (space.clone(), page.clone());
                self.spawn(move || {
                    let result = api.page(&sp, &pg);
                    Msg::Page(api, pg, result)
                });
            }
        }
        let stack = match self.tab {
            Tab::Todos => &mut self.todos,
            _ => &mut self.pages,
        };
        let id = page.clone();
        NavigationStack::push(stack, Screen::Page { space, page }, tx);
        // After typing, the title would get a ring.
        stack.mark_tx_nav_focus(false);
        if let Some(Load::Ready(page)) = self.opened.get(&id) {
            self.load_images(page);
        }
    }

    /// Opens a page from the to-do list, or on the Pages tab from an answer.
    fn show_page(&mut self, space: String, page: String, tx: &mut Tx) {
        if !matches!(self.session, Session::SignedIn(_)) {
            return;
        }
        if self.tab == Tab::Ask {
            self.show(Tab::Pages);
            self.pages = NavigationStackState::new(Screen::Pages);
        }
        self.commit(false, tx);
        tx.blur();
        self.open_page(space, page, tx);
    }

    fn failed(&mut self, error: api::Error) {
        if error == api::Error::SignedOut {
            self.sign_out();
        }
        self.pages_error = Some(error.to_string());
    }

    fn receive(&mut self, msg: Msg) {
        // Ignore the entire result, including errors and in-flight flags, if
        // this session ended. Even a new login with the same email is distinct.
        match &msg {
            Msg::Identity(api, _)
            | Msg::Synced(api, _)
            | Msg::Spaces(api, _)
            | Msg::Page(api, ..)
            | Msg::Answered(api, ..)
            | Msg::Undone(api, ..)
            | Msg::Personal(api, ..)
            | Msg::Image(api, ..)
                if !matches!(&self.session, Session::SignedIn(now) if Arc::ptr_eq(now, api)) =>
            {
                return;
            }
            Msg::Restored(..) if !matches!(self.session, Session::Starting) => return,
            Msg::SignedIn(_) if !matches!(self.session, Session::Finishing) => return,
            _ => {}
        }
        match msg {
            Msg::Restored(Some(api), _) | Msg::SignedIn(Ok(api)) => {
                if self
                    .store
                    .owner
                    .as_ref()
                    .is_some_and(|o| o.server != api.server)
                {
                    self.switch(None);
                }
                self.session = Session::SignedIn(api);
                self.pages_error = None;
                self.reconnect();
            }
            Msg::SignedOut => {
                if matches!(self.session, Session::SigningOut) {
                    self.session = Session::SignedOut;
                }
            }
            Msg::Identity(api, Ok(me)) if !me.email.trim().is_empty() => {
                let owner = Account {
                    server: api.server.clone(),
                    email: me.email,
                };
                if self.store.owner.as_ref() != Some(&owner) {
                    self.switch(Some(owner));
                    self.attaching = self.store.unowned().is_some();
                }
                self.identifying = false;
                self.verified = true;
                self.sync_error = None;
                self.reconnect();
            }
            Msg::Identity(_, result) => {
                self.identifying = false;
                let error = result.err().unwrap_or(api::Error::SignedOut);
                if error != api::Error::SignedOut {
                    self.sync_error = Some(error.to_string());
                    self.retry();
                }
                self.failed(error);
            }
            Msg::Synced(_, synced) => self.synced(synced),
            Msg::Retry => {
                self.retrying = false;
                self.reconnect();
            }
            Msg::Personal(_, n, result) => self.received_personal(n, result),
            Msg::Answered(_, id, result) => self.answered_ask(&id, result),
            Msg::Undone(_, id, result) => {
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
                    return self.failed(api::Error::SignedOut);
                }
                self.refresh_personal();
                self.changed_there();
            }
            Msg::Restored(None, sign_in) => {
                if self.store.owner.is_some() || !self.store.spaces.is_empty() {
                    self.switch(None);
                }
                self.session = match sign_in {
                    Some(sign_in) => Session::SigningIn(Some(sign_in)),
                    None => Session::SignedOut,
                };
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
            Msg::Spaces(_, Ok(spaces)) => {
                self.pages_error = None;
                self.store.spaces = spaces;
                self.show_made();
                self.save();
            }
            Msg::Spaces(_, Err(error)) => self.failed(error),
            Msg::Page(_, _, Ok(page)) => self.put_page(page),
            Msg::Page(_, id, Err(error)) => {
                let unsent = self.store.texts.iter().any(|c| c.page == id);
                let ready = matches!(self.opened.get(&id), Some(Load::Ready(_)));
                // The page as last read is better than an error in its place,
                // unless it has gone.
                if ready && (unsent || !matches!(error, api::Error::Refused(_))) {
                    if error == api::Error::SignedOut {
                        self.failed(error);
                    } else {
                        // Says so if there's no connection, and tries again.
                        self.sync();
                    }
                    return;
                }
                if let Some(file) = self.page_file(&id).filter(|_| ready) {
                    std::fs::remove_file(file).ok();
                }
                self.opened.insert(id, Load::Failed(error.to_string()));
                self.failed(error);
            }
            Msg::NoticeOver(n) => {
                if self.notice.as_ref().is_some_and(|notice| notice.n == n) {
                    self.notice = None;
                    self.sync();
                }
            }
            Msg::Image(_, src, bytes) => {
                if let Some(cache) = &self.cache {
                    self.images.insert(src, cache.load(bytes));
                }
            }
        }
    }

    /// Downloads a page's images, each shown as it arrives; one that fails
    /// shows its caption.
    fn load_images(&self, page: &Page) {
        let (Some(api), Some((space, _))) = (self.api(), self.reading()) else {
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
                    send.send(Msg::Image(api, src, bytes)).ok();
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

fn poll(s: &mut State, clock: f64, tx: &mut Tx) -> bool {
    let mut changed = false;
    while let Ok(msg) = s.receive.try_recv() {
        s.receive(msg);
        changed = true;
    }
    s.watch_cards(clock, tx);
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

fn on_visibility(s: &mut State, visible: bool, tx: &mut Tx) {
    if visible {
        s.reconnect();
    } else {
        // iOS may close the app while it's away.
        if matches!(&s.field, Some(f) if matches!(f.entry, Entry::Text(_))) {
            s.commit(false, tx);
        }
        s.tidy();
    }
}

/// Registry paper, overcoat and tweed. Only the mark and focus use tie blue.
fn theme(dark: bool, text_scale: f32) -> Kit {
    let hex =
        |light: &str, night: &str| rune::hex(if dark { night } else { light }).expect("a colour");
    // rune-kit's type is sized for a desktop; 1.2 brings body text to 17 pt.
    let mut k = Kit::from_palette_focus(
        PaletteSeed {
            bg: hex("#f4f1ea", "#1c2330"),
            fg: hex("#1c2330", "#ece8df"),
            accent: hex("#1c2330", "#ece8df"),
        },
        PaletteFocus::Custom(hex("#3586cf", "#a8c3dc")),
    )
    .with_touch_controls(true)
    .with_text_scale(1.2 * text_scale);
    // Cards, fields and buttons lie on the page as white paper.
    k.c.bg_base = hex("#ffffff", "#222a38");
    k.c.bg_button_neutral = k.c.bg_base;
    k.c.layer_01 = hex("#ebe6db", "#2e3748");
    k.c.layer_03 = k.c.layer_01;
    k.c.border_strong = hex("#e1dccf", "#343e50");
    k.c.text_muted = hex("#6b5a47", "#b8b2a6");
    k.c.text_faint = hex("#9a9890", "#8c8a83");
    k.c.warning.fg = hex("#a14f00", "#e5a052");
    // A switch that's on has an ink track, and the palette's knob is ink too.
    k.c.knob_on = k.c.bg_base;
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
        fill: Some(k.c.bg_base),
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
    matte(k, k.c.bg_accent, k.c.bg_base)
}

fn wordmark(k: &Kit) -> El {
    let shade = Color::srgb(if k.dark { 0x6e93b8 } else { 0xa8c3dc });
    let fold = rune::Shape::new().triangles(
        [
            [4., 20.],
            [10.5, 4.],
            [13., 20.],
            [10.5, 4.],
            [20., 20.],
            [13., 20.],
        ],
        [k.c.border_focus, shade],
    );
    row()
        .items_center()
        .gap(6.0)
        .pr(MARGIN - 4.0)
        .child(el().size(24.0, 24.0).shape(fold).a11y_hidden())
        .child(
            text("GUILLAM")
                .font(TextStyle {
                    size: 12.0,
                    weight: 500.0,
                    tracking: 2.88,
                    ..k.ty.small
                })
                .color(k.c.text_base),
        )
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
                        size: 30.0,
                        weight: 500.0,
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
    cx.focus_ring(2.0, 2.0, k.c.border_focus);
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
        let bar = |bottom: f32| match &s.field {
            Some(field) => field_bar(s, field, bottom, &k),
            None => tab_bar(s, bottom, &k),
        };
        let mut layer = Vec::new();
        if let Some(notice) = &s.notice {
            let below = if keyboard > 0.0 {
                keyboard + 4.0
            } else {
                bottom
            };
            layer.push(notice_bar(notice, below + TAB_BAR + 12.0, &k));
        }
        let root = if keyboard > 0.0 {
            root.child(bar(4.0)).pb(keyboard)
        } else {
            root.child(bar(bottom))
        };
        confirm_dialog(s, &k, &mut layer);
        root.children(layer)
    };
    let page = |stack: &NavigationStackState<Screen>, space: &str, page: &str| {
        // Back says where it goes, unless that's another page.
        let back = match stack.entries() {
            [_, _] if s.tab == Tab::Todos => "To-dos",
            [_, _] => "Pages",
            _ => "Back",
        };
        let id = s.real(page);
        NavigationPage::new(
            format!("page/{page}"),
            page_title(s, space, id),
            page_view(s, space, id, &k),
        )
        .back_label(back)
        .bar_fill(k.c.page)
    };
    let stack = match s.tab {
        Tab::Todos => NavigationStack::new("todos-nav", &s.todos)
            .bind(|s: &mut State| &mut s.todos)
            .on_pop(|s: &mut State, _, tx| s.commit(false, tx))
            .page(|screen| match screen {
                Screen::Page { space, page: id } => page(&s.todos, space, id),
                Screen::Topics => NavigationPage::new("topics", "Add to", topics(s, &k))
                    .bar_fill(k.c.page)
                    // Choosing one leads back to typing.
                    .focus_return("draft"),
                _ => NavigationPage::new(
                    "todos",
                    "To-dos",
                    titled("To-dos", Some(wordmark(&k)), todos(s, &k), top, &k),
                )
                .hide_bar(true),
            }),
        Tab::Ask => return root(personal::view(s, top, &k)),
        Tab::Pages => NavigationStack::new("pages-nav", &s.pages)
            .bind(|s: &mut State| &mut s.pages)
            .on_pop(|s: &mut State, _, tx| s.commit(false, tx))
            .page(|screen| match screen {
                Screen::Page { space, page: id } => page(&s.pages, space, id),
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
                        titled(
                            "Pages",
                            sign_out.or_else(|| Some(wordmark(&k))),
                            pages(s, &k),
                            top,
                            &k,
                        ),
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

fn confirm_dialog(s: &State, k: &Kit, layer: &mut Vec<El>) {
    let (title, description, action, confirm): (_, String, _, fn(&mut State)) = if s.leaving {
        (
            "Sign out?",
            "Unsent changes will wait on this iPhone until you sign back in to the same account."
                .into(),
            "Sign out",
            State::sign_out,
        )
    } else if s.attaching
        && let (Some(owner), Some(q)) = (&s.store.owner, s.store.unowned())
    {
        (
            "Send local work?",
            format!(
                "{} to-do or page changes and {} requests on this iPhone have no account. Send them to {} on {}?",
                q.todos.len() + q.made.len() + q.texts.len(),
                q.asks.len(),
                owner.email,
                owner.server
            ),
            "Send",
            |s| {
                if s.api().is_some() {
                    s.store.take_queue(&None);
                    s.show_made();
                    if s.save() {
                        s.reconnect();
                    }
                }
            },
        )
    } else if let Some((title, description, action)) = s.personal.confirmation() {
        (title, description.into(), action, State::confirm_personal)
    } else {
        return;
    };
    let close = |s: &mut State| {
        s.leaving = false;
        s.attaching = false;
        s.personal.confirming = false;
    };
    Dialog::alert("confirm-dialog", title)
        .description(description)
        .width(320.0)
        .fit()
        .close_button(false)
        .open(true)
        .on_close(close)
        .child(
            row()
                .w_full()
                .padding(16.0)
                .gap(8.0)
                .justify_end()
                .child(
                    Button::new(if s.attaching { "Not now" } else { "Back" })
                        .variant(ButtonVariant::Ghost)
                        .on_press(close)
                        .build(k)
                        .key("stay"),
                )
                .child(
                    Button::new(action)
                        .variant(ButtonVariant::Contrast)
                        .on_press(move |s: &mut State| {
                            close(s);
                            confirm(s);
                        })
                        .build(k)
                        .key("confirm"),
                ),
        )
        .build(k, layer);
}

/// Lucide's list-checks, message-circle and file-text.
static TODOS_ICON: Icon = Icon {
    name: "notes-todos",
    view: 24.0,
    body: r#"<path d="M13 5h8M13 12h8M13 19h8M3 17l2 2 4-4M3 7l2 2 4-4" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"#,
};
static CHAT_ICON: Icon = Icon {
    name: "notes-chat",
    view: 24.0,
    body: r#"<path d="M2.992 16.342a2 2 0 0 1 .094 1.167l-1.065 3.29a1 1 0 0 0 1.236 1.168l3.413-.998a2 2 0 0 1 1.099.092 10 10 0 1 0-4.777-4.719" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"/>"#,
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
        let mut mark = row().child(rune::icon(icon, 26.0).color(color));
        let mut name = label.to_owned();
        let n = s.personal.count();
        if tab == Tab::Ask && n > 0 {
            name = format!("{label}, needs you: {n}");
            mark = mark.child(
                text(n.to_string())
                    .font(
                        TextStyle {
                            size: 12.0,
                            weight: 600.0,
                            ..k.ty.small
                        }
                        .lh(14.0),
                    )
                    .color(k.c.warning.fg)
                    .absolute(28.0, 0.0),
            );
        }
        col()
            .key(key)
            .role("tab")
            .label(name)
            .checked(on)
            .grow(1.0)
            .h(TAB_BAR)
            .pt(4.0)
            .gap(4.5)
            .items_center()
            .child(mark)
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
                .child(tab(Tab::Ask, "tab/ask", "Chat", &CHAT_ICON))
                .child(tab(Tab::Pages, "tab/pages", "Pages", &PAGES_ICON)),
        )
}

/// Above the keyboard while a field is open, in place of the tabs.
fn field_bar(s: &State, field: &Field, bottom: f32, k: &Kit) -> El {
    let button = |key: &'static str, label: &'static str, weight: f32| {
        row()
            .key(key)
            .role("button")
            .label(label)
            .h(TAB_BAR)
            .px(MARGIN)
            .items_center()
            .preserve_focus_on_press(true)
            .press_fill(k.c.pressed)
            .child(
                text(label)
                    .font(TextStyle {
                        weight,
                        ..k.ty.body
                    })
                    .color(k.c.text_base),
            )
    };
    let mut bar = row().w_full().h(TAB_BAR).items_center();
    let deletes = match &field.entry {
        Entry::Reword(_) => true,
        Entry::Text(spot) => spot.was.is_some(),
        _ => false,
    };
    if deletes {
        let entry = field.entry.clone();
        bar = bar.child(button("field/delete", "Delete", 400.0).on_press(
            move |s: &mut State, tx: &mut Tx| {
                let deleted = match &entry {
                    Entry::Reword(key) => s.delete(key),
                    Entry::Text(spot) => s.write(spot, &TextEdit::default()).is_ok(),
                    _ => false,
                };
                if deleted {
                    s.field = None;
                    tx.blur();
                }
            },
        ));
        if let Entry::Reword(key) = &field.entry
            && s.can_bring_back(key, &field.edit.text)
        {
            bar = bar
                .child(button("field/bring-back", "Bring back", 500.0).on_press(State::bring_back));
        }
    }
    let done = button("field/done", "Done", 600.0).on_press(|s: &mut State, tx: &mut Tx| {
        s.commit(false, tx);
        tx.blur();
    });
    col()
        .key("field-bar")
        .w_full()
        .pb(bottom)
        .child(el().w_full().h(1.0).fill(k.c.border_strong).hairline())
        .child(bar.child(el().grow(1.0)).child(done))
}

/// What was just deleted, with Undo, `bottom` from the screen's edge.
fn notice_bar(notice: &Notice, bottom: f32, k: &Kit) -> El {
    let (paper, ink) = (k.c.text_base, k.c.page);
    let mut bar = row()
        .key("notice")
        .role("status")
        .pin(Some(MARGIN), None, Some(MARGIN), Some(bottom))
        .min_h(48.0)
        .pl(MARGIN)
        .items_center()
        .radius(CARD)
        .fill(paper)
        .child(
            text(notice.text.clone())
                .font(k.ty.ui)
                .color(ink)
                .truncate()
                .py(12.0)
                .pr(if notice.undo.is_some() { 0.0 } else { MARGIN })
                .grow(1.0)
                .min_w(0.0),
        );
    if notice.undo.is_some() {
        bar = bar.child(
            row()
                .key("notice/undo")
                .role("button")
                .label("Undo")
                .h(48.0)
                .px(MARGIN)
                .items_center()
                .preserve_focus_on_press(true)
                .child(
                    text("Undo")
                        .font(TextStyle {
                            weight: 600.0,
                            ..k.ty.ui
                        })
                        .color(ink),
                )
                .on_press(|s: &mut State| s.undelete()),
        );
    }
    bar
}

/// The open field, at the end of `line`. It wraps as what it stands in for
/// does.
fn field(s: &State, line: El, label: &str, k: &Kit) -> El {
    let Some(field) = &s.field else {
        return line;
    };
    let n = field.n;
    let hint = match field.entry {
        Entry::Add(_) | Entry::Text(Spot { was: None, .. }) => rune::EnterKeyHint::Next,
        _ => rune::EnterKeyHint::Done,
    };
    let (chip, ink) = (k.c.layer_03, k.c.text_base);
    let mut input = rune::text_input(&field.edit, k.ty.body)
        .key(field.key())
        .label(label.to_owned())
        .placeholder(label.to_owned(), k.c.text_faint)
        .color(k.c.text_base)
        .caret(k.c.text_base, k.selection())
        .rich_style(RichStyle {
            link: k.c.text_accent,
            code_fg: None,
            code_bg: k.c.layer_03,
            code_block_bg: k.c.layer_03,
            quote_bar: k.c.border_strong,
            marker: Some(k.c.text_muted),
        })
        .pill_style(move |_| PillStyle::new().bg(chip).fg(ink).radius(4.0))
        .on_edit(|s: &mut State| match &mut s.field {
            Some(field) => &mut field.edit,
            None => &mut s.scratch,
        })
        .on_submit(|s: &mut State, tx: &mut Tx| s.commit(true, tx))
        .on_focus_lost(move |s: &mut State, tx: &mut Tx| {
            if s.field.as_ref().is_some_and(|f| f.n == n) {
                s.commit(false, tx);
            }
        })
        .grow(1.0)
        .min_w(0.0);
    // In a list, Return starts the next item.
    if !field.edit.return_inserts_newline() {
        input = input.enter_key_hint(hint);
    }
    line.key(field.row()).child(
        row()
            .grow(1.0)
            .min_w(0.0)
            .min_h(48.0)
            .items_center()
            .py(10.0)
            .pr(MARGIN)
            .child(input),
    )
}

/// Whether the open field is for `entry`, on a tab's first screen (`root`) or
/// one over it.
fn entering(s: &State, entry: &Entry, root: bool) -> bool {
    let field = s.field.as_ref();
    field.is_some_and(|f| f.entry == *entry && f.root == root)
}

/// A row that opens a field to name a page, or that field.
fn new_page_row(s: &State, space: &str, label: &str, root: bool, k: &Kit) -> El {
    let entry = Entry::Name(space.to_owned());
    let line = row().w_full().min_h(48.0).items_center();
    if entering(s, &entry, root) {
        return field(s, line.pl(MARGIN), "Name", k);
    }
    line.px(MARGIN)
        .gap(10.0)
        .key(format!("{}/{space}", if root { "new" } else { "pick/new" }))
        .role("button")
        .label(label.to_owned())
        .preserve_focus_on_press(true)
        .press_fill(k.c.pressed)
        .child(rune::icon(&glyphs::PLUS, 18.0).color(k.c.text_muted))
        .child(text(label.to_owned()).font(k.ty.body).color(k.c.text_muted))
        .on_press(move |s: &mut State, tx: &mut Tx| s.begin(entry.clone(), tx))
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
            s.todos.mark_tx_nav_focus(false);
        });
    let add = card(vec![field, into], k).key("add").mt(4.0).mb(12.0);

    let shown: Vec<&Todo> = s
        .store
        .todos
        .iter()
        .filter(|t| !t.deleted && (!t.done || t.lingers))
        .collect();
    let mut list = col().key("list").w_full().pb(24.0);
    if let Some(needs) = personal::needs_you(s, k) {
        list = list.child(needs.mb(12.0));
    }
    if shown.is_empty() {
        list = list.child(note("Nothing to do.", k));
    }
    let loose: Vec<El> = shown
        .iter()
        .filter(|t| t.topic.is_none())
        .map(|t| todo_row(s, t, None, true, k))
        .collect();
    if !loose.is_empty() {
        list = list.child(card(loose, k));
    }
    for topic in listed_topics(s, &shown) {
        let items: Vec<&&Todo> = shown
            .iter()
            .filter(|t| t.topic.as_ref().is_some_and(|on| on.page == topic.page))
            .collect();
        list = list.child(topic_group(s, topic, &items, k));
    }
    if let Some(personal) = s.store.spaces.iter().find(|e| e.space.kind == "personal") {
        let row = new_page_row(s, &personal.space.id, "New topic", true, k);
        list = list.child(
            if entering(s, &Entry::Name(personal.space.id.clone()), true) {
                card(vec![row], k).mt(16.0)
            } else {
                row.mt(12.0)
            },
        );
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

/// The topics on the list, by name with the personal Space's first: every page
/// at the top of a Space, and any other with something to do.
fn listed_topics(s: &State, shown: &[&Todo]) -> Vec<Topic> {
    let mut topics: Vec<Topic> = Vec::new();
    for entry in &s.store.spaces {
        for page in &entry.pages {
            let used = || {
                shown
                    .iter()
                    .any(|t| t.topic.as_ref().is_some_and(|on| on.page == page.id))
            };
            let top = depth(page) == 0 && entry.space.role != "viewer";
            if !is_inbox(&entry.space.kind, &page.path) && (top || used()) {
                topics.push(Topic {
                    space: entry.space.id.clone(),
                    page: page.id.clone(),
                    title: page.title.clone(),
                });
            }
        }
    }
    // One whose page isn't known here yet.
    for topic in shown.iter().filter_map(|t| t.topic.as_ref()) {
        if !topics.iter().any(|t| t.page == topic.page) {
            topics.push(topic.clone());
        }
    }
    topics.sort_by_cached_key(|t| {
        let team = s.team_name(&t.space).unwrap_or_default().to_lowercase();
        (team, t.title.to_lowercase())
    });
    topics
}

/// A topic: its name, which opens its page, an arrow that hides its to-dos, a
/// + to add one, and the to-dos.
fn topic_group(s: &State, topic: Topic, items: &[&&Todo], k: &Kit) -> El {
    let c = &k.c;
    let name = match s.team_name(&topic.space) {
        Some(space) => format!("{space} · {}", topic.title),
        None => topic.title.clone(),
    };
    let folded = s.store.folded.contains(&topic.page);
    let (space, page) = (topic.space.clone(), topic.page.clone());
    let icon_button = |key: String, label: String, icon: &'static Icon, size: f32, w: f32| {
        el().key(key)
            .role("button")
            .label(label)
            .size(w, 44.0)
            .shrink_by(0.0)
            .center()
            .preserve_focus_on_press(true)
            .child(rune::icon(icon, size).color(c.text_muted))
    };
    let mut head = row()
        .w_full()
        .h(44.0)
        .mt(12.0)
        .pl(6.0)
        .pr(MARGIN)
        .items_center();
    head = if items.is_empty() {
        head.child(el().w(36.0))
    } else {
        let (icon, verb) = if folded {
            (&glyphs::CHEVRON_RIGHT, "Show")
        } else {
            (&glyphs::CHEVRON_DOWN, "Hide")
        };
        let page = page.clone();
        head.child(
            icon_button(
                format!("fold/{page}"),
                format!("{verb} to-dos in {name}"),
                icon,
                16.0,
                36.0,
            )
            .on_press(move |s: &mut State, tx: &mut Tx| {
                s.commit(false, tx);
                if !s.store.folded.remove(&page) {
                    s.store.folded.insert(page.clone());
                }
                s.save();
            }),
        )
    };
    head = head.child(
        row()
            .key(format!("topic/{page}"))
            .role("button")
            .label(format!("Open {name}"))
            .h_full()
            .min_w(0.0)
            .items_center()
            .child(
                text(name.clone())
                    .font(TextStyle {
                        weight: 500.0,
                        ..k.ty.ui
                    })
                    .color(c.text_base)
                    .truncate(),
            )
            .on_press({
                let page = page.clone();
                move |s: &mut State, tx: &mut Tx| s.show_page(space.clone(), page.clone(), tx)
            }),
    );
    let left = items.iter().filter(|t| !t.done).count();
    if folded && left > 0 {
        head = head.child(
            text(left.to_string())
                .font(k.ty.ui)
                .color(c.text_muted)
                .pl(8.0),
        );
    }
    head = head.child(el().grow(1.0));
    let entry = Entry::Add(Some(topic.clone()));
    let adding = entering(s, &entry, true);
    if s.can_edit(&topic.space) {
        head = head.child(
            icon_button(
                format!("add/{page}"),
                format!("Add a to-do to {name}"),
                &glyphs::PLUS,
                20.0,
                44.0,
            )
            .on_press({
                let page = page.clone();
                move |s: &mut State, tx: &mut Tx| {
                    s.store.folded.remove(&page);
                    s.begin(entry.clone(), tx);
                }
            }),
        );
    }
    let mut rows: Vec<El> = Vec::new();
    if !folded {
        rows.extend(items.iter().map(|t| todo_row(s, t, None, true, k)));
    }
    if adding {
        rows.push(new_todo_row(s, k));
    }
    let group = col().w_full().child(head);
    if rows.is_empty() {
        group
    } else {
        group.child(card(rows, k))
    }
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
        Session::Starting | Session::SigningOut => return None,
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
            let message = match s.waiting() {
                0 => error.clone(),
                1 => format!("1 change waiting to send. {error}"),
                n => format!("{n} changes waiting to send. {error}"),
            };
            (
                message,
                Some(action("Retry", "banner/retry", State::reconnect)),
            )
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

fn circle(done: bool, k: &Kit) -> El {
    let c = &k.c;
    let check = el()
        .size(22.0, 22.0)
        .shrink_by(0.0)
        .center()
        .radius(11.0)
        .border(1.5, if done { c.text_faint } else { c.text_muted });
    if !done {
        return check;
    }
    check
        .fill(c.layer_03)
        .child(rune::icon(&glyphs::CHECK_SMALL, 14.0).color(c.text_muted))
}

/// Room for a thumb around a circle that lines up with the text above, and
/// with the first line of the words beside it at any text size.
fn circle_box(k: &Kit) -> El {
    let body = k.ty.body;
    let line = if body.line_height > 0.0 {
        body.line_height
    } else {
        1.25 * body.size
    };
    row()
        .w(50.0)
        .h((line + 20.0).max(48.0))
        .pl(MARGIN)
        .shrink_by(0.0)
        .items_center()
}

/// The circle ticks a to-do, and its words open to be changed. `label` shows
/// them another way, such as with their formatting.
fn todo_row(s: &State, todo: &Todo, label: Option<El>, root: bool, k: &Kit) -> El {
    let c = &k.c;
    let key = todo.key();
    let space = todo.at.as_ref().map(|at| &at.space);
    let editable = space.is_none_or(|space| s.can_edit(space));
    // The list may have it too, under the page.
    let on = if root { "" } else { "page/" };
    let line = row().w_full().min_h(48.0).items_start();
    if entering(s, &Entry::Reword(key.clone()), root) {
        let line = line.child(circle_box(k).child(circle(todo.done, k)));
        return field(s, line, "To-do", k);
    }
    let words = label.unwrap_or_else(|| {
        let label = text(todo.text.clone())
            .font(k.ty.body)
            .color(if todo.done { c.text_faint } else { c.text_base })
            .wrap();
        if todo.done {
            label.strike(0, todo.text.len(), None)
        } else {
            label
        }
    });
    let mut words = col()
        .key(format!("{on}words/{key}"))
        .grow(1.0)
        .min_w(0.0)
        .min_h(48.0)
        .justify_center()
        .py(10.0)
        .pr(MARGIN)
        .child(words);
    let mut tick = circle_box(k)
        .key(format!("{on}todo/{key}"))
        .role("checkbox")
        .label(todo.text.clone())
        .checked(todo.done)
        .child(circle(todo.done, k));
    if editable {
        let (ticked, reworded) = (todo.clone(), todo.clone());
        tick = tick
            .preserve_focus_on_press(true)
            .on_press(move |s: &mut State, tx: &mut Tx| {
                s.hold(&ticked);
                s.toggle(&ticked.key());
                tx.haptic(Haptic::Impact(ImpactStrength::Light));
            });
        words = words
            .role("button")
            .label(format!("Edit {}", todo.text))
            .preserve_focus_on_press(true)
            .press_fill(c.pressed)
            .on_press(move |s: &mut State, tx: &mut Tx| {
                s.hold(&reworded);
                s.begin(Entry::Reword(reworded.key()), tx);
            });
    }
    line.child(tick).child(words)
}

/// The row a new to-do is typed in, where it will go.
fn new_todo_row(s: &State, k: &Kit) -> El {
    let line = row()
        .w_full()
        .min_h(48.0)
        .items_start()
        .child(circle_box(k).child(circle(false, k)));
    field(s, line, "Add a to-do", k)
}

/// The chat: what needs the person, the conversation with the newest last, and
/// the composer, just above the tabs or the keyboard.
fn ask_view(s: &State, k: &Kit) -> El {
    let mut body = col().w_full().h_full();
    // While typing, the keyboard leaves room for the conversation only.
    if !s.ask.focused
        && let Some(open) = personal::summary(s, k)
    {
        body = body.child(open.mb(8.0));
    }
    let asks = &s.store.asks;
    let mut list = col().key("asks").w_full().pt(8.0).pb(16.0).gap(20.0);
    if asks.is_empty() {
        list = list.child(if personal::loading(s) {
            note("Loading…", k)
        } else {
            col()
                .w_full()
                .gap(8.0)
                .child(note(
                    "Ask about your pages, add to-dos or plan a follow-up.",
                    k,
                ))
                .child(starters(s, k))
        });
    }
    let hidden = if s.personal.earlier {
        0
    } else {
        asks.len().saturating_sub(RECENT)
    };
    if hidden > 0 {
        list = list.child(
            row().w_full().justify_center().child(
                Button::new("Earlier messages")
                    .variant(ButtonVariant::GhostMuted)
                    .on_press(|s: &mut State| s.personal.earlier = true)
                    .build(k)
                    .key("ask/earlier"),
            ),
        );
    }
    let sending = asks.iter().find(|a| a.waiting()).map(|a| &a.id);
    let year = crate::this_year();
    let mut day = String::new();
    for ask in &asks[hidden..] {
        if !ask.at.is_empty() {
            let date = crate::sydney_date(&ask.at, year);
            if date != day {
                list = list.child(
                    row()
                        .w_full()
                        .justify_center()
                        .child(text(date.clone()).font(k.ty.small).color(k.c.text_muted)),
                );
                day = date;
            }
        }
        list = list.child(ask_row(s, ask, sending == Some(&ask.id), k));
    }
    body = body.child(
        col()
            .key("ask-scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec::stick_bottom())
            .keyboard_dismiss_mode(KeyboardDismissMode::OnDrag)
            .child(list),
    );
    body = body.children(personal::progress(s, k));
    if let Some(error) = &s.error {
        body = body.child(note(error, k).key("error").color(k.c.text_base));
    }
    if !s.verified
        && let Some(banner) = banner(s, k)
    {
        body = body.child(banner.mb(8.0));
    }
    body.child(composer(s, k))
}

fn composer(s: &State, k: &Kit) -> El {
    let field = TextArea::new(&s.ask)
        .label("Ask Guillam")
        .placeholder("Ask Guillam")
        .auto_grow(1, 6)
        .on_edit(|s: &mut State| &mut s.ask)
        .plain()
        .width(None)
        .build(k)
        .key("ask")
        .grow(1.0)
        .min_w(0.0);
    let send = Button::new("Send")
        .variant(ButtonVariant::Contrast)
        .disabled(s.ask.text.trim().is_empty())
        .on_press(|s: &mut State, tx: &mut Tx| {
            s.ask();
            // The keyboard would cover the answer and its Undo.
            tx.blur();
            tx.scroll_to_bottom("ask-scroll");
        })
        .build(&main_action(k))
        .key("ask/send")
        .shrink_by(0.0);
    row()
        .mx(MARGIN)
        .mb(8.0)
        .pl(6.0)
        .pr(6.0)
        .py(6.0)
        .gap(6.0)
        .items_end()
        .radius(20.0)
        .fill(k.c.bg_base)
        .border(1.0, k.c.border_strong)
        .child(field)
        .child(send)
}

/// Words for the composer to start from, where nothing's been asked yet.
fn starters(s: &State, k: &Kit) -> El {
    let mut list = row().w_full().px(MARGIN).gap(8.0).flex_wrap();
    // Not over something being written.
    if !s.ask.text.trim().is_empty() {
        return list;
    }
    for (i, (label, words)) in [
        ("What’s still to do?", "What’s still to do?"),
        ("Add a to-do", "Add a to-do: "),
        ("Plan a follow-up", "Follow up on "),
    ]
    .into_iter()
    .enumerate()
    {
        list = list.child(
            Button::new(label)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.ask = crate::focused(words);
                    tx.focus("ask", false);
                })
                .build(k)
                .key(format!("starter/{i}")),
        );
    }
    list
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
            (Session::SignedIn(_), None) if sending && s.asking => "Working on it…".into(),
            (Session::SignedIn(_), Some(error)) if sending => format!("Waiting to send. {error}"),
            _ => "Waiting to send.".into(),
        };
        return item.child(note(&status, k).py(0.0));
    }
    let Some(turn) = &ask.turn else {
        let error = ask.error.as_deref().unwrap_or_default();
        let id = ask.id.clone();
        return item
            .child(
                note(&format!("Not sent. {error}"), k)
                    .py(0.0)
                    .color(c.text_base),
            )
            .child(
                row().w_full().px(MARGIN).justify_end().child(
                    Button::new("Edit")
                        .on_press(move |s: &mut State, tx: &mut Tx| s.recall_ask(&id, tx))
                        .build(k)
                        .key(format!("recall/{}", ask.id)),
                ),
            );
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
    let mut rows = personal::followups(s, &ask.id, k);
    for (i, change) in turn.changes.iter().enumerate() {
        let on = &change.page.title;
        let what = match (&*change.state, &*change.kind) {
            ("undone", _) => "Undone".into(),
            ("kept", _) => "Changed since, so not undone".into(),
            (_, "page") => "New page".into(),
            (_, "notes") => format!("Notes added on {on}"),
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
                    .disabled(!s.verified || s.undoing.is_some())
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
        let mut rows: Vec<El> = entry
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
        if entry.space.kind == "personal" {
            rows.push(new_page_row(s, &entry.space.id, "New topic", false, k));
        }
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
    if s.verified && s.store.unowned().is_some() {
        list = list.child(
            Button::new("Send local work…")
                .on_press(|s: &mut State| s.attaching = true)
                .build(k)
                .key("attach")
                .mx(MARGIN),
        );
    }
    if let Some(error) = &s.pages_error {
        list = list.child(note(error, k).key("error"));
    } else if s.store.spaces.is_empty() {
        list = list.child(note("Loading…", k));
    }
    for entry in &s.store.spaces {
        list = list.child(
            heading(&entry.space.name, 2.0 * MARGIN, k).key(format!("space/{}", entry.space.id)),
        );
        let editable = entry.space.role != "viewer";
        if entry.pages.is_empty() && !editable {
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
        let mut rows: Vec<El> = rows.collect();
        if editable {
            rows.push(new_page_row(s, &entry.space.id, "New page", true, k));
        }
        list = list.child(card(rows, k));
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
        Session::SigningOut => return card.child(line("Signing out…")),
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
                .placeholder("https://guillam.example.com")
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

/// The to-dos on a page as they are with what was changed here: the page's
/// own, `None` where one is deleted, then the ones it doesn't have yet.
fn todos_on(s: &State, space: &str, page: &Page) -> (Vec<Option<Todo>>, Vec<Todo>) {
    let topic = s.topic_of(space, &page.id);
    let at = Place {
        space: space.to_owned(),
        page: page.id.clone(),
    };
    let there: Vec<Todo> = page
        .todos
        .iter()
        .map(|t| Todo {
            id: t.id.clone(),
            text: t.text.clone(),
            topic: topic.clone(),
            done: t.checked,
            at: Some(at.clone()),
            checked: t.checked,
            // The list leaves it out, so its place there may be another's.
            name: Some(format!("{}/{} here", page.id, t.id)),
            ..Todo::default()
        })
        .collect();
    let todos = &s.store.todos;
    let pairs = pair(todos, &there);
    let on_page = |t: &Todo| match &t.at {
        Some(place) => *place == at,
        None => t.topic.as_ref().map(|t| &t.page) == topic.as_ref().map(|t| &t.page),
    };
    let new = (0..todos.len())
        .filter(|i| !pairs.contains(&Some(*i)))
        .map(|i| &todos[i])
        .filter(|t| !t.deleted && on_page(t))
        .cloned()
        .collect();
    let own = there
        .into_iter()
        .zip(&pairs)
        .map(|(there, here)| match here {
            Some(i) if todos[*i].deleted => None,
            Some(i) => Some(todos[*i].clone()),
            None => Some(there),
        })
        .collect();
    (own, new)
}

fn page_view(s: &State, space: &str, id: &str, k: &Kit) -> El {
    let page = match s.opened.get(id) {
        None | Some(Load::Loading) => return scroll("page-scroll", note("Loading…", k)),
        Some(Load::Failed(error)) => return scroll("page-scroll", note(error, k)),
        Some(Load::Ready(page)) => page,
    };
    let editable = s.can_edit(space);
    let entry = Entry::Add(s.topic_of(space, id));
    let (own, new) = todos_on(s, space, page);
    let shown = s.shown(id).unwrap_or_else(|| page.clone());
    let parts = doc::parts(&shown);
    // A server that doesn't say what the page's to-dos are leaves them to read.
    let tasks: usize = parts.iter().map(|p| doc::tasks(&p.markdown).len()).sum();
    let known = own.len() == tasks;
    let set_in = |indent: usize| 8.0 * indent.min(10) as f32;
    // The text being typed on this page.
    let mut typing = match &s.field {
        Some(Field {
            entry: Entry::Text(spot),
            root: false,
            ..
        }) if spot.page == id => Some(spot),
        _ => None,
    };
    let text_field = |indent: usize| {
        let line = row().w_full().items_start().pl(MARGIN + set_in(indent));
        field(s, line, "Text", k)
    };

    let mut more: Vec<El> = new.iter().map(|t| todo_row(s, t, None, false, k)).collect();
    if entering(s, &entry, false) {
        more.push(new_todo_row(s, k));
    }
    let mut body = col().w_full().pt(8.0).pb(24.0);
    if let Some(banner) = banner(s, k) {
        body = body.child(banner.mt(8.0));
    } else if let Some(error) = &s.pages_error {
        body = body.child(note(error, k).key("error").color(k.c.text_base));
    }
    if parts.is_empty() && more.is_empty() && typing.is_none() {
        body = body.child(note("Nothing on this page yet.", k));
    }
    // What's on the page, and whether each has to-dos.
    let mut rows: Vec<(bool, Option<El>)> = Vec::new();
    let mut n = 0;
    for part in parts {
        if let Some(i) = part.block {
            let block = &shown.blocks[i];
            let open = typing.and_then(|spot| spot.was.as_ref());
            if open.is_some_and(|was| was.id == block.id) {
                typing = None;
                rows.push((false, Some(text_field(part.indent))));
                continue;
            }
            let words = page_text(s, space, part.markdown, n, &own, false, k);
            let mut line = col()
                .key(format!("page/text/{}", block.id))
                .w_full()
                .pl(MARGIN + set_in(part.indent))
                .pr(MARGIN)
                .py(if part.item { 4.0 } else { 8.0 })
                .child(words);
            if editable {
                let spot = Spot {
                    space: space.to_owned(),
                    page: id.to_owned(),
                    was: Some(block.clone()),
                    after: i.checked_sub(1).map(|i| shown.blocks[i].id.clone()),
                };
                // Said without its Markdown.
                let plain = crate::rich::parse(&block.text).filter(|_| !shown.is_rich());
                let words = plain.map_or_else(|| block.text.clone(), |doc| doc.text);
                line = line
                    .role("button")
                    .label(format!("Edit {words}"))
                    .preserve_focus_on_press(true)
                    .press_fill(k.c.pressed)
                    .on_press(move |s: &mut State, tx: &mut Tx| {
                        s.begin(Entry::Text(spot.clone()), tx)
                    });
            }
            rows.push((false, Some(line)));
            continue;
        }
        let tasks = doc::tasks(&part.markdown);
        for piece in doc::pieces(&part.markdown, if known { &tasks } else { &[] }) {
            match piece {
                doc::Piece::Task {
                    n: at,
                    indent,
                    words,
                } => {
                    let row = own[n + at].as_ref().map(|todo| {
                        // Its formatting shows until it's reworded here.
                        let label = (words != todo.text && todo.said.is_none())
                            .then(|| formatted(space, &words, todo.done, k));
                        todo_row(s, todo, label, false, k).pl(set_in(indent))
                    });
                    rows.push((true, row));
                }
                doc::Piece::Text {
                    first,
                    indent,
                    markdown,
                } => {
                    let has = known && !doc::tasks(&markdown).is_empty();
                    let ticks = known && editable;
                    let text = page_text(s, space, markdown, n + first, &own, ticks, k);
                    let text = text.pl(MARGIN + set_in(indent)).pr(MARGIN).py(8.0);
                    rows.push((has, Some(text)));
                }
            }
        }
        n += tasks.len();
    }
    // New to-dos go after the last one, which is where the server puts them.
    let last = rows.iter().rposition(|(todo, _)| *todo);
    for (i, (_, row)) in rows.into_iter().enumerate() {
        body = body.children(row);
        if Some(i) == last {
            body = body.children(std::mem::take(&mut more));
        }
    }
    body = body.children(more);
    // New text, or a block that went while it was being changed.
    if typing.is_some() {
        body = body.child(text_field(0));
    }
    let body = scroll("page-scroll", body);
    if !editable || s.field.is_some() {
        return body;
    }
    let button = |key: &'static str, label: &'static str, entry: Entry| {
        row()
            .key(key)
            .role("button")
            .label(label)
            .h(44.0)
            .grow(1.0)
            .min_w(0.0)
            .gap(8.0)
            .center()
            .radius(CARD)
            .fill(k.c.bg_base)
            .press_fill(k.c.pressed)
            .child(rune::icon(&glyphs::PLUS, 18.0).color(k.c.text_base))
            .child(
                text(label)
                    .font(TextStyle {
                        weight: 500.0,
                        ..k.ty.body
                    })
                    .color(k.c.text_base),
            )
            .on_press(move |s: &mut State, tx: &mut Tx| s.begin(entry.clone(), tx))
    };
    let end = Entry::Text(Spot {
        space: space.to_owned(),
        page: id.to_owned(),
        was: None,
        // A page made here has no blocks until the server gives it a heading,
        // which text goes below.
        after: Some(shown.blocks.last().map_or(String::new(), |b| b.id.clone())),
    });
    let buttons = [
        button("page/add", "Add a to-do", entry),
        button("page/add-text", "Add text", end),
    ];
    // Side by side, large text wouldn't fit.
    let add = if k.ty.body.size > 22.0 {
        col().children(buttons.map(|b| b.grow(0.0).w_full()))
    } else {
        row().children(buttons)
    };
    let add = add.w_full().px(MARGIN).py(8.0).gap(8.0);
    col().w_full().h_full().child(body).child(add)
}

fn open_link(s: &mut State, space: &str, url: &str, tx: &mut Tx) {
    match url.strip_prefix("notes:") {
        Some(page) => s.open_page(space.to_owned(), page.into(), tx),
        // A link the phone can't open does nothing.
        None => drop(tx.open_url(url)),
    }
}

/// A to-do's words with their formatting and links.
fn formatted(space: &str, words: &str, done: bool, k: &Kit) -> El {
    let mut k = k.clone();
    let mut source = words.to_owned();
    if done {
        k.c.text_base = k.c.text_faint;
        source = format!("~~{words}~~");
    }
    let space = space.to_owned();
    Markdown::new(source)
        .on_link_tx(move |s: &mut State, url: &str, tx: &mut Tx| open_link(s, &space, url, tx))
        .render(&MarkdownStyle::from_kit(&k))
}

/// Part of a page that isn't a to-do on a line of its own. The to-dos it does
/// hold count from `first`, and tick.
fn page_text(
    s: &State,
    space: &str,
    mut markdown: String,
    first: usize,
    todos: &[Option<Todo>],
    ticks: bool,
    k: &Kit,
) -> El {
    let at = doc::tasks(&markdown);
    let todos: Vec<Option<Todo>> = todos.iter().skip(first).take(at.len()).cloned().collect();
    if ticks {
        for (at, todo) in at.iter().zip(&todos) {
            let done = todo.as_ref().is_some_and(|t| t.done);
            markdown.replace_range(at + 1..at + 2, if done { "x" } else { " " });
        }
    }
    // To-dos look as they do on the list, with room for a thumb.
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
    let (space, images) = (space.to_owned(), s.images.clone());
    let mut text = Markdown::new(markdown)
        .selectable(true)
        .images(move |src| images.get(src).cloned())
        .on_link_tx(move |s: &mut State, url: &str, tx: &mut Tx| open_link(s, &space, url, tx));
    if ticks {
        text = text.on_task_tx(move |s: &mut State, _, offset, _, tx| {
            let n = at.iter().position(|a| *a == offset);
            if let Some(Some(todo)) = n.and_then(|n| todos.get(n)) {
                s.hold(todo);
                s.toggle(&todo.key());
                tx.haptic(Haptic::Impact(ImpactStrength::Light));
            }
        });
    }
    col().w_full().child(text.render(&style))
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
            space: space("sp_team", "team", "Guillam team"),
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

fn sample_session(s: &mut State, api: Arc<Api>) {
    s.store.owner = Some(Account {
        server: api.server.clone(),
        email: "sam@example.com".into(),
    });
    s.verified = true;
    s.session = Session::SignedIn(api);
    s.received_personal(0, Ok(api::Personal::default()));
}

fn sample_asks(s: &mut State) {
    sample(s);
    s.tab = Tab::Ask;
    sample_session(s, Arc::new(Api::unreachable()));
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
        at: if id == "c" {
            "2027-01-05T23:00:00Z".into()
        } else {
            "2027-01-03T22:10:00Z".into()
        },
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
            at: String::new(),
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
        todos: fixture
            .blocks
            .iter()
            .filter(|b| b.kind() == "todo")
            .map(|b| api::Todo {
                id: b.id.clone(),
                text: b.text.clone(),
                checked: b.rest.get("checked").is_some(),
                ..Default::default()
            })
            .collect(),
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
            ("ask-proposal", personal::sample_proposal),
            ("ask-card", |s| {
                personal::sample_proposal(s);
                s.personal.card = Some("soil".into());
            }),
            ("ask-result", |s| {
                personal::sample_proposal(s);
                s.personal.card = Some("gaps".into());
            }),
            ("ask-refused", |s| {
                sample_asks(s);
                let last = s.store.asks.last_mut().expect("the sample");
                last.error = Some("Keep it to 4000 characters.".into());
            }),
            ("needs-you", personal::sample_needs),
            ("followups", personal::sample_review),
            ("memory", personal::sample_memory),
            ("ask-empty", |s| {
                s.session = Session::SignedOut;
                s.tab = Tab::Ask;
            }),
            ("page", sample_page),
        ],
        // San Francisco, which iOS keeps under these names.
        families: ("System Font", ".SF UI Mono"),
        ..AppSpec::new("Guillam", (390.0, 844.0), init, view)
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
        sample_session(&mut rt.state, api.clone());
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
        rt.update(|s, _| {
            s.receive(Msg::Undone(
                api.clone(),
                id.clone(),
                Ok(turn("done", "undone")),
            ))
        });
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
    fn local_work_waits_for_consent_and_returns_only_to_its_owner() {
        let account = |server: &str, email: &str| {
            Some(Account {
                server: server.into(),
                email: email.into(),
            })
        };
        let alice = account("https://one.example", "alice@example.com");
        let mut store: Store = serde_json::from_str(
            r#"{
            "spaces": [], "todos": [{"id":"t", "text":"Milk", "topic":null, "done":false}],
            "asks": [{"id":"a", "text":"Eggs", "turn":null, "error":null}]
        }"#,
        )
        .unwrap();
        store.switch(alice.clone());
        assert!(store.asks.is_empty() && store.todos.is_empty());
        assert!(store.unowned().is_some());
        store.take_queue(&None);
        assert_eq!(store.asks[0].id, "a");
        assert_eq!(store.todos[0].id, "t");
        store.switch(None);
        let mut store: Store =
            serde_json::from_slice(&serde_json::to_vec(&store).unwrap()).unwrap();
        for other in [
            account("https://one.example", "bob@example.com"),
            account("https://two.example", "alice@example.com"),
        ] {
            store.switch(other);
            assert!(store.asks.is_empty() && store.todos.is_empty());
            assert!(store.unowned().is_none());
        }
        store.switch(alice);
        assert_eq!(store.asks[0].id, "a");
        assert_eq!(store.todos[0].id, "t");
    }

    #[test]
    fn no_sends_before_me_and_no_old_results_after_sign_out() {
        let mut s = init();
        let path = scratch("session");
        s.path = Some(path.clone());
        let api = Arc::new(Api::unreachable());
        s.session = Session::SignedIn(api.clone());
        s.add_to("Milk", None);
        s.ask = TextEdit::new("Eggs");
        s.ask();
        assert!(!s.asking && !s.syncing);
        s.receive(Msg::Identity(
            api.clone(),
            Ok(api::Me {
                email: "sam@example.com".into(),
                name: "Sam".into(),
            }),
        ));
        assert!(s.attaching && s.store.asks.is_empty() && s.store.todos.is_empty());
        s.switch(None);
        s.session = Session::SignedIn(Arc::new(Api::unreachable()));
        s.undoing = Some("other".into());
        s.receive(Msg::Undone(
            api.clone(),
            "old".into(),
            Err(api::Error::SignedOut),
        ));
        s.receive(Msg::Page(
            api,
            "old".into(),
            Ok(blank_page("old", "Old".into())),
        ));
        assert_eq!(s.undoing.as_deref(), Some("other"));
        assert!(s.opened.is_empty() && matches!(s.session, Session::SignedIn(_)));
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn needs_you_opens_the_review_and_memory_is_reachable_from_ask() {
        let mut s = init();
        personal::sample_needs(&mut s);
        let mut rt = runtime(s);
        assert!(rt.state.draft.focused);
        tap(&mut rt, "needs-you");
        assert!(rt.state.tab == Tab::Ask);
        for key in [
            "follow-due",
            "follow-draft",
            "follow-save",
            "follow-done",
            "follow-cancel",
        ] {
            assert!(rt.find(key).is_some(), "missing {key}");
        }
        tap(&mut rt, "back-to-ask");
        tap(&mut rt, "memory");
        assert!(rt.find("memory-text").is_some() && rt.find("weekly").is_some());
        tap(&mut rt, "memory-clear");
        assert!(rt.find("confirm").is_some());
    }

    #[test]
    fn the_chat_runs_down_to_a_docked_composer_and_takes_back_what_was_refused() {
        let path = scratch("chat");
        let mut s = init();
        sample_asks(&mut s);
        s.path = Some(path.clone());
        for n in 0..RECENT {
            let mut old = s.store.asks[1].clone();
            old.id = format!("old-{n}");
            s.store.asks.insert(0, old);
        }
        s.store.asks.last_mut().unwrap().error = Some("Too long.".into());
        let mut rt = runtime(s);
        let y =
            |rt: &Runtime<State>, key: &str| rt.find(key).unwrap_or_else(|| panic!("no {key}")).1;
        // The newest is last, just above the composer, which is by the tabs.
        assert!(y(&rt, "ask/c") < y(&rt, "ask/d"));
        assert!(y(&rt, "recall/d") < y(&rt, "ask"));
        assert!(y(&rt, "ask") < y(&rt, "tab/ask"));
        assert!(y(&rt, "ask") > 844.0 / 2.0);
        // The sample's four, then the eight newest of those before them.
        assert!(rt.find("ask/old-11").is_none());

        rt.state.ask = TextEdit::new("And the beans?");
        rt.frame(1.0 / 60.0);
        tap(&mut rt, "recall/d");
        assert_eq!(
            rt.state.ask.text,
            "Which seeds did I order last spring?\n\nAnd the beans?"
        );
        assert!(rt.state.store.asks.iter().all(|a| a.id != "d"));

        rt.update(|s, _| s.personal.earlier = true);
        rt.frame(1.0 / 60.0);
        assert!(rt.find("ask/old-11").is_some());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_switch_thats_on_shows_its_thumb() {
        for dark in [false, true] {
            let k = theme(dark, 1.0);
            assert_ne!(k.c.knob_on, k.c.bg_accent, "dark: {dark}");
        }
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
            ..Synced::default()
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
            let took = |settled: Vec<Todo>| Synced {
                settled,
                list: Some(vec![on("pg_a", "a", "Milk", ticked)]),
                ..Synced::default()
            };
            let settled = sent.clone();
            // Or that answer was lost, and only a later list shows it.
            for synced in [took(settled), took(vec![])] {
                let mut todos = s.store.todos.clone();
                merge(&mut todos, synced);
                assert_eq!(texts(&todos), [("Milk", !ticked)]);
                assert!(todos[0].waiting(), "the second change still has to go");
                // Once that's sent too, nothing waits.
                let settled = todos.clone();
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
    fn deleting_one_from_markdown_leaves_the_others_as_they_were() {
        // Milk is deleted and Eggs ticked, then Bread ticked during the sync,
        // by when the server has numbered them again.
        let mut todos = vec![
            on("pg", "b.0", "Milk", false),
            on("pg", "b.1", "Eggs", false),
            on("pg", "b.2", "Bread", false),
        ];
        todos[0].deleted = true;
        todos[1].done = true;
        todos[1].lingers = true;
        let settled = todos[..2].to_vec();
        todos[2].done = true;
        let keys: Vec<String> = todos.iter().map(Todo::key).collect();
        merge(
            &mut todos,
            Synced {
                settled,
                list: Some(vec![
                    on("pg", "b.0", "Eggs", true),
                    on("pg", "b.1", "Bread", false),
                    on("pg", "b.2", "Added elsewhere", false),
                ]),
                ..Synced::default()
            },
        );
        let expected = [("Eggs", true), ("Bread", true), ("Added elsewhere", false)];
        assert_eq!(texts(&todos), expected);
        let waiting: Vec<bool> = todos.iter().map(Todo::waiting).collect();
        assert_eq!(waiting, [false, true, false]);
        // What's on screen keeps its key, and no two share one.
        assert_eq!([todos[0].key(), todos[1].key()], keys[1..]);
        assert_ne!(todos[2].key(), todos[1].key());
    }

    #[test]
    fn new_words_survive_a_sync_and_a_lost_answer() {
        let mut s = init();
        s.store.todos = vec![on("pg", "a", "Mlk", false)];
        let reword = |s: &mut State, text: &str| {
            let todo = &mut s.store.todos[0];
            let before = std::mem::replace(&mut todo.text, text.into());
            todo.said.get_or_insert(before);
        };
        reword(&mut s, "Milk");
        let sent = s.store.todos.clone();
        let list = |text| Some(vec![on("pg", "a", text, false)]);
        // The answer was lost: the next list shows the server took it.
        let mut todos = sent.clone();
        let lost = Synced {
            list: list("Milk"),
            ..Synced::default()
        };
        merge(&mut todos, lost);
        assert_eq!(texts(&todos), [("Milk", false)]);
        // Reworded again while the first was being sent.
        reword(&mut s, "Oat milk");
        let took = Synced {
            settled: sent,
            list: list("Milk"),
            ..Synced::default()
        };
        merge(&mut s.store.todos, took);
        let todo = &s.store.todos[0];
        assert_eq!((&*todo.text, todo.base()), ("Oat milk", "Milk"));
        assert!(todo.waiting());
        let took = Synced {
            settled: s.store.todos.clone(),
            list: list("Oat milk"),
            ..Synced::default()
        };
        merge(&mut s.store.todos, took);
        assert_eq!(texts(&s.store.todos), [("Oat milk", false)]);
        assert!(!s.store.todos[0].waiting());
    }

    fn type_in(rt: &mut Runtime<State>, text: &str) {
        rt.key(KeyEvent::from(Key::Text(text.into())));
        rt.frame(1.0 / 60.0);
    }

    fn enter(rt: &mut Runtime<State>) {
        rt.key(KeyEvent::from(Key::Enter));
        for _ in 0..3 {
            rt.frame(1.0 / 60.0);
        }
    }

    #[test]
    fn a_topic_takes_to_dos_where_it_is_and_stays_hidden_until_shown() {
        let path = scratch("fold");
        let mut s = init();
        sample(&mut s);
        s.path = Some(path.clone());
        let mut rt = runtime(s);
        // One with nothing to do is listed too, and one Return leads to the next.
        tap(&mut rt, "add/pg_releases");
        for text in ["Tag it", "Tell people"] {
            type_in(&mut rt, text);
            enter(&mut rt);
        }
        assert!(rt.state.field.is_some());
        enter(&mut rt);
        assert!(rt.state.field.is_none(), "Return on nothing closes it");
        let on_page = |s: &Store, page: &str| -> Vec<String> {
            let on = |t: &&Todo| t.topic.as_ref().is_some_and(|t| t.page == page);
            s.todos.iter().filter(on).map(|t| t.text.clone()).collect()
        };
        assert_eq!(
            on_page(&rt.state.store, "pg_releases"),
            ["Tag it", "Tell people"]
        );

        assert!(rt.find("todo/d").is_some());
        tap(&mut rt, "fold/pg_garden");
        assert!(rt.find("todo/d").is_none());
        let mut s = init();
        s.store = Store::load(&path).expect("reads");
        s.path = Some(path.clone());
        let mut rt = runtime(s);
        assert!(rt.find("todo/d").is_none(), "hidden after a restart");
        // Adding to it shows it again.
        tap(&mut rt, "add/pg_garden");
        assert!(rt.find("todo/d").is_some());
        type_in(&mut rt, "Water");
        // Tapping elsewhere saves what's typed.
        tap(&mut rt, "draft");
        assert_eq!(on_page(&rt.state.store, "pg_garden").len(), 3);
        assert!(rt.state.field.is_none() && rt.state.draft.focused);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_to_do_is_reworded_or_deleted_where_it_is() {
        let path = scratch("reword");
        let mut s = init();
        sample(&mut s);
        s.path = Some(path.clone());
        let mut rt = runtime(s);
        let text = |rt: &Runtime<State>, id: &str| {
            let todo = rt.state.store.todos.iter().find(|t| t.id == id).unwrap();
            (todo.text.clone(), todo.done, todo.deleted)
        };
        tap(&mut rt, "words/a");
        type_in(&mut rt, " soon");
        enter(&mut rt);
        assert_eq!(
            text(&rt, "a"),
            ("Renew passport soon".into(), false, false),
            "the words open it, and don't tick it"
        );
        tap(&mut rt, "words/a");
        tap(&mut rt, "field/delete");
        assert!(text(&rt, "a").2 && rt.find("todo/a").is_none());
        tap(&mut rt, "notice/undo");
        assert!(!text(&rt, "a").2 && rt.find("todo/a").is_some());
        // Taking out all its words deletes it too.
        tap(&mut rt, "words/a");
        rt.state.field.as_mut().unwrap().edit = TextEdit::new("");
        tap(&mut rt, "field/done");
        assert!(text(&rt, "a").2 && rt.state.notice.is_some());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_new_topic_takes_to_dos_while_the_server_makes_it() {
        let path = scratch("made");
        let mut s = init();
        sample(&mut s);
        s.path = Some(path.clone());
        let mut rt = runtime(s);
        tap(&mut rt, "new/sp_personal");
        type_in(&mut rt, "Year 9 camp");
        enter(&mut rt);
        type_in(&mut rt, "Book the bus");
        enter(&mut rt);
        type_in(&mut rt, "Pack");
        let id = rt.state.store.made[0].page.id.clone();
        let api = Arc::new(Api::unreachable());
        sample_session(&mut rt.state, api.clone());
        let real = PageSummary {
            id: "pg_camp".into(),
            path: "year-9-camp".into(),
            title: "Year 9 camp".into(),
            ..Default::default()
        };
        let synced = Synced {
            made: vec![(id, real)],
            ..Synced::default()
        };
        rt.update(|s, _| s.receive(Msg::Synced(api.clone(), synced)));
        rt.frame(1.0 / 60.0);
        // Still typing in it.
        type_in(&mut rt, " tents");
        enter(&mut rt);
        assert!(rt.state.store.made.is_empty());
        let camp: Vec<&str> = (rt.state.store.todos.iter())
            .filter(|t| t.topic.as_ref().is_some_and(|t| t.page == "pg_camp"))
            .map(|t| &*t.text)
            .collect();
        assert_eq!(camp, ["Book the bus", "Pack tents"]);
        // The same name again is the same topic.
        let again = rt.state.make_page("sp_personal", "year 9 Camp").unwrap();
        assert_eq!(again.page, "pg_camp");
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    fn shopping(marks: [&str; 2]) -> Page {
        let text = format!("- [{}] Bread\n- [{}] **Cheese**", marks[0], marks[1]);
        let todo = |n: usize, text| {
            let checked = marks[n] == "x";
            serde_json::json!({ "id": format!("a.{n}"), "text": text, "checked": checked })
        };
        serde_json::from_value(serde_json::json!({
            "id": "pg", "path": "shopping", "title": "Shopping", "updatedAt": "",
            "format": "simple", "blocks": [{ "id": "a", "type": "list", "text": text }],
            "todos": [todo(0, "Bread"), todo(1, "Cheese")],
        }))
        .unwrap()
    }

    #[test]
    fn a_page_opens_over_the_list_and_its_to_dos_change_there() {
        let path = scratch("page");
        let mut s = init();
        sample(&mut s);
        s.path = Some(path.clone());
        sample_session(&mut s, Arc::new(Api::unreachable()));
        s.store.spaces[0].pages.push(PageSummary {
            id: "pg".into(),
            path: "shopping".into(),
            title: "Shopping".into(),
            ..Default::default()
        });
        s.opened
            .insert("pg".into(), Load::Ready(shopping(["x", " "])));
        let mut rt = runtime(s);
        tap(&mut rt, "topic/pg");
        assert!(rt.state.tab == Tab::Todos && rt.state.reading().is_some());
        let shows = |s: &State| {
            let Some(Load::Ready(page)) = s.opened.get("pg") else {
                panic!("no page");
            };
            let (own, new) = todos_on(s, "sp_personal", page);
            own.into_iter()
                .flatten()
                .chain(new)
                .map(|t| (t.text, t.done))
                .collect::<Vec<_>>()
        };
        // Quick taps all count, on one that was ticked before too.
        for key in ["a.0", "a.1", "a.0"] {
            tap(&mut rt, &format!("page/todo/pg/{key} here"));
        }
        tap(&mut rt, "page/add");
        type_in(&mut rt, "Olives");
        enter(&mut rt);
        enter(&mut rt);
        let bread = |on| ("Bread".to_owned(), on);
        let cheese = |on| ("Cheese".to_owned(), on);
        let olives = ("Olives".to_owned(), false);
        assert_eq!(
            shows(&rt.state),
            [bread(true), cheese(true), olives.clone()]
        );
        // The words open there as they do on the list, formatting and all.
        tap(&mut rt, "page/words/pg/a.1 here");
        type_in(&mut rt, " (hard)");
        enter(&mut rt);
        assert_eq!(shows(&rt.state)[1].0, "Cheese (hard)");
        tap(&mut rt, "tab/todos");
        assert!(rt.state.todos.top() == &Screen::Todos);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn page_text_changes_offline_and_the_page_opens_after_a_restart() {
        let path = scratch("text");
        let start = || {
            let mut s = init();
            sample(&mut s);
            sample_session(&mut s, Arc::new(Api::unreachable()));
            s.path = Some(path.clone());
            s.tab = Tab::Pages;
            s
        };
        let page: Page = serde_json::from_value(serde_json::json!({
            "id": "pg_garden", "path": "garden", "title": "Garden", "updatedAt": "2",
            "format": "rich", "blocks": [
                { "id": "h", "rev": 1, "type": "heading", "level": 1, "text": "Garden" },
                { "id": "a", "rev": 4, "type": "paragraph", "text": "Two beds" },
                { "id": "b", "rev": 1, "type": "paragraph", "text": "Old plan" },
                { "id": "t", "rev": 1, "type": "todo", "text": "Dig", "level": 1, "notes": { "text": "Deep" } },
            ],
            "todos": [{ "id": "t", "text": "Dig", "checked": false, "notes": { "text": "Deep" } }],
        }))
        .unwrap();
        let mut s = start();
        s.receive(Msg::Page(
            s.api().unwrap(),
            "pg_garden".into(),
            Ok(page.clone()),
        ));
        // One read before it, which took longer, doesn't replace it.
        let mut late = page.clone();
        late.updated_at = "1".into();
        late.blocks.clear();
        s.receive(Msg::Page(s.api().unwrap(), "pg_garden".into(), Ok(late)));
        let says = |s: &State| -> Vec<String> {
            let page = s.shown("pg_garden").expect("the page");
            page.blocks.into_iter().map(|b| b.text).collect()
        };
        let mut rt = runtime(s);
        tap(&mut rt, "page/pg_garden");
        tap(&mut rt, "page/text/a");
        type_in(&mut rt, ", and a pond");
        enter(&mut rt);
        tap(&mut rt, "page/add-text");
        for text in ["First", "Second"] {
            type_in(&mut rt, text);
            enter(&mut rt);
        }
        enter(&mut rt);
        assert!(rt.state.field.is_none(), "Return on nothing closes it");
        tap(&mut rt, "page/text/b");
        tap(&mut rt, "field/delete");
        let left = ["Garden", "Two beds, and a pond", "Dig", "First", "Second"];
        assert_eq!(says(&rt.state), left);
        tap(&mut rt, "notice/undo");
        assert_eq!(says(&rt.state)[2], "Old plan");
        tap(&mut rt, "page/text/b");
        tap(&mut rt, "field/delete");

        // After a restart, still out of reach. What the app doesn't know about
        // a to-do is kept with the page.
        let mut s = start();
        s.store = Store::load(&path).expect("reads");
        s.verified = false;
        let kept = s.kept_page("pg_garden").expect("kept");
        assert_eq!(kept.blocks, page.blocks);
        assert_eq!(kept.todos[0].rest["notes"]["text"], "Deep");
        let mut rt = runtime(s);
        tap(&mut rt, "page/pg_garden");
        assert_eq!(says(&rt.state), left);
        assert_eq!(rt.state.texts_waiting(), 4);

        // Typed again while the first was being sent: only that still waits.
        let sent = rt.state.store.texts.clone();
        tap(&mut rt, "page/text/a");
        type_in(&mut rt, "!");
        enter(&mut rt);
        let mut there = page;
        pending::plan(&mut there, &sent);
        let texts = &mut rt.state.store.texts;
        merge_texts(texts, &sent, std::slice::from_ref(&there));
        rt.state.put_page(there);
        assert_eq!(rt.state.texts_waiting(), 1);
        assert_eq!(says(&rt.state)[1], "Two beds, and a pond!");
        let mut kept = rt.state.kept_page("pg_garden").unwrap();
        let plan = pending::plan(&mut kept, &rt.state.store.texts);
        assert!(plan.edits.len() == 1 && !plan.clashed);

        let owner = rt.state.store.owner.clone();
        rt.update(|s, _| s.sign_out());
        assert!(rt.state.kept_page("pg_garden").is_none() && rt.state.store.texts.is_empty());
        let mut store = Store::load(&path).unwrap();
        store.switch(Some(Account {
            server: owner.as_ref().unwrap().server.clone(),
            email: "other@example.com".into(),
        }));
        assert!(store.texts.is_empty());
        store.switch(owner);
        assert_eq!(store.texts.len(), 1);
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn typing_over_what_changed_elsewhere_keeps_the_words_still_waiting() {
        let path = scratch("both");
        let mut s = init();
        s.path = Some(path.clone());
        let page = |format: &str, at: &str, blocks: serde_json::Value| -> Page {
            serde_json::from_value(serde_json::json!({
                "id": "pg", "path": "p", "title": "P", "updatedAt": at,
                "format": format, "blocks": blocks,
            }))
            .unwrap()
        };
        let spot = |s: &State, block: usize| Spot {
            space: "sp".into(),
            page: "pg".into(),
            was: Some(s.shown("pg").unwrap().blocks[block].clone()),
            after: None,
        };
        let type_at = |s: &mut State, spot: &Spot, text: &str| {
            let rich = !spot.was.as_ref().unwrap().kind().is_empty();
            let mut edit = doc::block_editor(spot.was.as_ref(), rich);
            edit.insert(text);
            s.write(spot, &edit).unwrap();
        };
        let says = |s: &State| -> Vec<String> {
            let page = s.shown("pg").unwrap();
            page.blocks.into_iter().map(|b| b.text).collect()
        };
        let para = |rev: u64, text: &str| serde_json::json!([{ "id": "a", "rev": rev, "type": "paragraph", "text": text }]);
        s.put_page(page("rich", "1", para(1, "One")));
        let at = spot(&s, 0);
        type_at(&mut s, &at, " mine");
        s.put_page(page("rich", "2", para(2, "Theirs")));
        let at = spot(&s, 0);
        type_at(&mut s, &at, " too");
        assert_eq!(says(&s), ["Theirs too", "One mine"]);
        let at = spot(&s, 1);
        type_at(&mut s, &at, "!");
        assert_eq!(says(&s), ["Theirs too", "One mine!"]);

        // A list whose page was made rich while it was being typed in.
        s.store.texts.clear();
        s.put_page(page(
            "simple",
            "3",
            serde_json::json!([{ "id": "a", "text": "- one\n- two" }]),
        ));
        let at = spot(&s, 0);
        let item = |id: &str, text: &str| serde_json::json!({ "id": id, "rev": 1, "type": "bullet", "text": text });
        let items = serde_json::json!([item("a", "one"), item("b", "two")]);
        s.put_page(page("rich", "4", items));
        type_at(&mut s, &at, "!\nthree\nfour");
        let both = ["one", "two!", "three", "four"];
        assert_eq!(says(&s), both);
        let ids = |s: &State| -> Vec<String> {
            let page = s.shown("pg").unwrap();
            page.blocks.into_iter().map(|b| b.id).collect()
        };
        assert_eq!(ids(&s), ids(&s), "a row keeps its key from frame to frame");
        let at = spot(&s, 0);
        type_at(&mut s, &at, " more");
        assert_eq!(says(&s), ["one more", "two!", "three", "four"]);
        // Everything sent is done with, however many changes a block had.
        let sent = s.store.texts.clone();
        merge_texts(&mut s.store.texts, &sent, &[]);
        assert!(s.store.texts.is_empty());
        std::fs::remove_dir_all(path.parent().unwrap()).ok();
    }

    #[test]
    fn a_tick_the_server_turned_down_comes_undone() {
        let mut todo = on("pg_a", "a", "Old words", false);
        todo.done = true;
        todo.lingers = true;
        let settled = vec![todo.clone()];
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

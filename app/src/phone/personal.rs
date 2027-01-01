//! Private work lives on the server. The phone caches the conversation with
//! its outbox, but not memory or follow-up drafts.

use super::*;
use crate::guillam::{
    MEMORY_EDITS, REVIEW_SCOPE, STILL_ANSWERING, card_accept, card_dismiss, card_needs_you,
    card_remembered, card_status, card_working, gist,
};
use api::{Card, FollowUp, Personal, Request};
use rune_kit::Switch;

/// Server history is newest first. An accepted request replaces its local
/// copy even when its POST never answered; everything still waiting stays.
fn history(local: &mut Vec<Ask>, turns: Vec<Request>) {
    let mut asks: Vec<_> = turns
        .into_iter()
        .rev()
        .map(|r| Ask {
            id: r.id,
            text: r.text,
            at: r.at,
            turn: Some(r.turn),
            error: None,
        })
        .collect();
    for old in local.drain(..) {
        if let Some(known) = asks.iter_mut().find(|a| a.id == old.id) {
            if old.turn == known.turn && !old.waiting() {
                known.error = old.error;
            }
        } else if old.turn.is_none() || old.waiting() {
            asks.push(old);
        }
    }
    *local = asks;
}

fn actionable(f: &FollowUp) -> bool {
    matches!(f.state.as_str(), "proposed" | "due" | "changed")
}

fn active(f: &FollowUp) -> bool {
    actionable(f) || f.state == "scheduled"
}

fn status(f: &FollowUp) -> &'static str {
    match f.state.as_str() {
        "due" if f.late => "Overdue",
        "due" => "Due",
        "changed" => "Source changed",
        "scheduled" => "Scheduled",
        _ => "Proposed",
    }
}

enum Write {
    Propose(String),
    Decide,
    Memory,
    Weekly,
    Card,
}

/// Something open: a follow-up, a suggestion or a page review.
#[derive(Clone, Copy)]
enum Item<'a> {
    FollowUp(&'a FollowUp),
    Card(&'a Card),
}

impl Item<'_> {
    fn actionable(self) -> bool {
        match self {
            Item::FollowUp(f) => actionable(f),
            Item::Card(c) => card_needs_you(c),
        }
    }
}

/// Where to go once unsaved edits are let go.
enum Leave {
    Chat,
    Review(Box<FollowUp>),
}

#[derive(Default)]
pub(super) struct Desk {
    data: Option<Personal>,
    /// Only the last read may land. A write supersedes earlier reads; reads
    /// requested during it wait so an old snapshot can't undo the change.
    serial: u64,
    next_check: Option<f64>,
    saving: Option<Write>,
    refresh_after: bool,
    error: Option<String>,
    /// `error` is why the server refused a change. The read that follows
    /// mustn't clear it before it's been seen.
    refused: bool,
    /// Hold the revision the person actually saw, not the latest on refresh.
    review: Option<FollowUp>,
    due: TextEdit,
    draft: TextEdit,
    memory_revision: Option<u32>,
    memory: TextEdit,
    /// The suggestion or page review shown, by its ID. It opens over whatever
    /// is being edited, which Back returns to.
    pub(super) card: Option<String>,
    /// What `confirming` asks about, when that's losing edits.
    leave: Option<Leave>,
    pub(super) confirming: bool,
    /// Show the requests before the recent ones.
    pub(super) earlier: bool,
}

impl Desk {
    fn open(&self) -> impl Iterator<Item = &FollowUp> {
        self.data
            .iter()
            .flat_map(|p| &p.followups)
            .filter(|f| active(f))
    }

    /// Every suggestion and page review still open. Saved ones are only in
    /// Memory.
    fn cards(&self) -> impl Iterator<Item = &Card> {
        self.data
            .iter()
            .flat_map(|p| &p.cards)
            .filter(|c| c.state != "saved")
    }

    /// All that's open, whichever request made it: what needs the person, then
    /// the rest.
    fn items(&self) -> Vec<Item<'_>> {
        let mut items: Vec<_> = self
            .open()
            .map(Item::FollowUp)
            .chain(self.cards().map(Item::Card))
            .collect();
        items.sort_by_key(|i| !i.actionable());
        items
    }

    /// How many follow-ups, suggestions and page reviews need the person.
    pub(super) fn count(&self) -> usize {
        self.items().iter().filter(|i| i.actionable()).count()
    }

    /// The follow-up or memory open has edits the server doesn't.
    fn unsaved(&self) -> bool {
        if let Some(f) = &self.review {
            return self.due.text.trim() != f.due || self.draft.text != f.draft;
        }
        self.memory_revision.is_some()
            && self
                .data
                .as_ref()
                .is_some_and(|p| p.memory != self.memory.text)
    }

    /// Goes there, asking first if that would lose edits.
    fn leave_to(&mut self, to: Leave) {
        if self.unsaved() {
            self.leave = Some(to);
            self.confirming = true;
        } else {
            self.go(to);
        }
    }

    /// Puts away why a change was refused, once the person moves on.
    fn heard(&mut self) {
        if std::mem::take(&mut self.refused) {
            self.error = None;
        }
    }

    fn go(&mut self, to: Leave) {
        self.heard();
        match to {
            Leave::Chat => {
                self.card = None;
                self.review = None;
                self.memory_revision = None;
            }
            Leave::Review(f) => self.review(*f),
        }
    }

    /// Opens a follow-up, or goes back to the edits already open on it.
    fn open_followup(&mut self, f: FollowUp) {
        if self.unsaved() && self.review.as_ref().is_some_and(|r| r.id == f.id) {
            self.card = None;
        } else {
            self.leave_to(Leave::Review(Box::new(f)));
        }
    }

    /// Asks before cancelling a follow-up or clearing memory.
    fn confirm(&mut self) {
        self.leave = None;
        self.confirming = true;
    }

    fn review(&mut self, f: FollowUp) {
        self.heard();
        self.card = None;
        self.memory_revision = None;
        self.due = TextEdit::new(f.due.clone());
        self.draft = TextEdit::new(f.draft.clone());
        self.review = Some(f);
    }

    fn edit_memory(&mut self) {
        self.heard();
        if let Some(p) = &self.data {
            self.review = None;
            self.memory_revision = Some(p.revision);
            self.memory = TextEdit::new(p.memory.clone());
        }
    }

    pub(super) fn confirmation(&self) -> Option<(&'static str, &'static str, &'static str)> {
        if !self.confirming {
            return None;
        }
        Some(if self.leave.is_some() {
            (
                "Discard your edits?",
                "What you changed hasn’t been saved.",
                "Discard",
            )
        } else if self.card.is_some() {
            (
                "Dismiss review?",
                "This removes the result from all your devices. The page stays as it is.",
                "Dismiss",
            )
        } else if self.memory_revision.is_some() {
            (
                "Clear memory?",
                "This removes your private memory on every device. Your pages and requests stay.",
                "Clear",
            )
        } else {
            (
                "Cancel follow-up?",
                "The to-do will stay on its page.",
                "Cancel follow-up",
            )
        })
    }
}

impl State {
    pub(super) fn refresh_personal(&mut self) {
        if self.personal.saving.is_some() {
            self.personal.refresh_after = true;
        } else {
            self.personal_request(None, Api::personal);
        }
    }

    fn personal_request(
        &mut self,
        write: Option<Write>,
        work: impl FnOnce(&Api) -> Result<Personal, api::Error> + Send + 'static,
    ) {
        let Some(api) = self.api() else { return };
        if self.personal.saving.is_some() || self.path.is_none() {
            return;
        }
        self.personal.serial += 1;
        self.personal.next_check = None;
        let n = self.personal.serial;
        if write.is_some() {
            self.personal.heard();
        }
        self.personal.saving = write;
        self.spawn(move || {
            let result = work(&api);
            Msg::Personal(api, n, result)
        });
    }

    pub(super) fn received_personal(&mut self, n: u64, result: Result<Personal, api::Error>) {
        if n != self.personal.serial {
            return;
        }
        let write = self.personal.saving.take();
        let again = std::mem::take(&mut self.personal.refresh_after);
        match result {
            Ok(mut data) => {
                if write.is_some() || !self.personal.refused {
                    self.personal.error = None;
                    self.personal.refused = false;
                }
                // If a turn finished while the mutation ran, its own newer
                // answer (or Undo) is already local; the next read orders it.
                if !again {
                    history(&mut self.store.asks, std::mem::take(&mut data.turns));
                    self.save();
                    self.send_ask();
                }
                let unsaved = self.personal.unsaved();
                self.personal.data = Some(data);
                match write {
                    Some(Write::Propose(id)) => {
                        let item = self.personal.open().find(|f| f.id == id).cloned();
                        if let Some(f) = item {
                            self.personal.review(f);
                        }
                    }
                    Some(Write::Decide) => {
                        self.personal.review = None;
                        self.changed_there();
                    }
                    Some(Write::Memory) => self.personal.edit_memory(),
                    Some(Write::Card) => {
                        // It closes once it's dealt with. A review that was
                        // started stays, to show how it's going.
                        let shown = self.personal.card.take();
                        self.personal.card =
                            shown.filter(|id| self.personal.cards().any(|c| c.id == *id));
                        // What was saved shows in a memory editor under it
                        // that nobody has typed in.
                        if self.personal.memory_revision.is_some() && !unsaved {
                            self.personal.edit_memory();
                        }
                    }
                    _ => {}
                }
            }
            Err(api::Error::SignedOut) => return self.failed(api::Error::SignedOut),
            Err(error) => {
                // Losing the connection on the next read doesn't replace it.
                if write.is_none() && self.personal.refused {
                    if matches!(error, api::Error::Other(_)) {
                        self.retry();
                    }
                    return;
                }
                self.personal.refused = write.is_some() && !matches!(error, api::Error::Other(_));
                self.personal.error = Some(match &error {
                    api::Error::Other(_) => "Couldn’t reach Guillam. Check your connection.".into(),
                    _ => error.to_string(),
                });
                if matches!(error, api::Error::Other(_)) {
                    self.retry();
                }
                if write.is_some() && matches!(error, api::Error::Conflict(_)) {
                    self.refresh_personal();
                    return;
                }
            }
        }
        if again {
            self.refresh_personal();
        }
    }

    /// Recheck scheduled work while the app is open. A wake-up consults the
    /// current session, never a credential held by a sleeping thread.
    pub(super) fn watch_cards(&mut self, clock: f64, tx: &mut Tx) {
        let d = &mut self.personal;
        if !self.verified || self.path.is_none() || d.saving.is_some() || self.retrying {
            return;
        }
        let wait = if d.cards().any(card_working) {
            10.0
        } else if d.cards().any(|c| c.state == "queued") || d.open().any(|f| f.state == "scheduled")
        {
            60.0
        } else {
            return;
        };
        let next = *d.next_check.get_or_insert(clock + wait);
        if next > clock {
            tx.wake_at(next);
        } else {
            self.refresh_personal();
        }
    }

    /// Approves (`accept`) or puts away (`dismiss`) a card as it was shown.
    fn decide_card(&mut self, card: Card, action: &'static str) {
        self.personal_request(Some(Write::Card), move |api| api.card(&card, action));
    }

    /// Only rich to-do blocks have stable IDs. Markdown items, including
    /// Markdown embedded on a rich page, have a positional `.n` suffix.
    pub(super) fn can_bring_back(&self, key: &str, typed: &str) -> bool {
        self.api().is_some()
            && self.personal.saving.is_none()
            // It opens in place of what's being edited.
            && !self.personal.unsaved()
            && self.store.todos.iter().any(|t| {
                t.key() == key
                    && !t.done
                    && !t.waiting()
                    && !t.id.contains('.')
                    && t.text == typed
                    && t.at.as_ref().is_some_and(|at| {
                        self.store
                            .spaces
                            .iter()
                            .any(|s| s.space.kind == "personal" && s.space.id == at.space)
                    })
            })
    }

    pub(super) fn bring_back(&mut self, tx: &mut Tx) {
        let Some(Field {
            entry: Entry::Reword(key),
            edit,
            ..
        }) = &self.field
        else {
            return;
        };
        if !self.can_bring_back(key, &edit.text) {
            return;
        }
        let Some(t) = self.store.todos.iter().find(|t| t.key() == *key) else {
            return;
        };
        let Some(at) = &t.at else { return };
        let (page, todo) = (at.page.clone(), t.id.clone());
        self.field = None;
        tx.blur();
        self.show(Tab::Ask);
        let existing = self
            .personal
            .open()
            .find(|f| f.page == page && f.todo == todo)
            .cloned();
        if let Some(f) = existing {
            self.personal.review(f);
            return;
        }
        self.personal.go(Leave::Chat);
        let id = api::todo_id();
        self.personal_request(Some(Write::Propose(id.clone())), move |api| {
            api.propose(&id, &page, &todo, "tomorrow 09:00", "")
        });
    }

    fn decide(&mut self, action: &'static str) {
        let Some(item) = &self.personal.review else {
            return;
        };
        let (id, revision) = (item.id.clone(), item.revision);
        let (due, draft) = if action == "save" {
            (
                self.personal.due.text.trim().to_owned(),
                self.personal.draft.text.clone(),
            )
        } else {
            (String::new(), String::new())
        };
        self.personal_request(Some(Write::Decide), move |api| {
            api.decide(&id, revision, action, &due, &draft)
        });
    }

    fn save_memory(&mut self, value: String) {
        let Some(rev) = self.personal.memory_revision else {
            return;
        };
        self.personal_request(Some(Write::Memory), move |api| api.memory(rev, &value));
    }

    pub(super) fn confirm_personal(&mut self) {
        if let Some(to) = self.personal.leave.take() {
            self.personal.go(to);
        } else if let Some(id) = &self.personal.card {
            let item = self
                .personal
                .cards()
                .find(|c| c.id == *id && c.state == "ready")
                .cloned();
            if let Some(card) = item {
                self.decide_card(card, "dismiss");
            }
        } else if self.personal.memory_revision.is_some() {
            self.save_memory(String::new());
        } else {
            self.decide("cancel");
        }
    }
}

/// One compact line of work, never a second inbox in front of capture.
pub(super) fn needs_you(s: &State, k: &Kit) -> Option<El> {
    if s.personal.count() == 0 {
        return None;
    }
    open_line(s, "needs-you", k)
}

/// What's open in one line, which opens the first to review, with the others
/// under it. Amber only when one needs the person.
fn open_line(s: &State, key: &'static str, k: &Kit) -> Option<El> {
    let desk = &s.personal;
    let items = desk.items();
    let first = *items.first()?;
    let n = desk.count();
    let (title, color) = if n > 0 {
        (format!("Needs you · {n}"), k.c.warning.fg)
    } else {
        (format!("Follow-ups · {}", items.len()), k.c.text_muted)
    };
    let name = match first {
        Item::FollowUp(f) => f.title.clone(),
        Item::Card(c) => gist(&c.text),
    };
    let (follow, card_id) = match first {
        Item::FollowUp(f) => (Some(f.clone()), None),
        Item::Card(c) => (None, Some(c.id.clone())),
    };
    let line = row()
        .key(key)
        .role("button")
        .label(format!("{title}. Review {name}"))
        .w_full()
        .items_center()
        .gap(12.0)
        .px(MARGIN)
        .py(10.0)
        .press_fill(k.c.pressed)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(text(title).font(k.ty.small_medium).color(color))
                .child(text(name).font(k.ty.body).color(k.c.text_base).truncate()),
        )
        .child(rune::icon(&glyphs::CHEVRON_RIGHT, 14.0).color(k.c.text_muted))
        .on_press(move |s: &mut State, tx: &mut Tx| {
            tx.blur();
            if s.tab != Tab::Ask {
                s.show(Tab::Ask);
            }
            if s.personal.saving.is_some() {
                return;
            }
            match &follow {
                // Edits left open are what shows, until they're dealt with.
                Some(_) if s.personal.unsaved() => s.personal.card = None,
                Some(f) => s.personal.review(f.clone()),
                None => s.personal.card = card_id.clone(),
            }
        });
    Some(card(vec![line], k))
}

fn review_row(f: &FollowUp, prefix: &str, k: &Kit) -> El {
    let item = f.clone();
    let reload = prefix == "reload";
    let what = format!("{} · {}", status(f), crate::followup_time(&f.due));
    result_row(format!("{prefix}/{}", f.id), &f.title, &what, false, k).on_press(
        move |s: &mut State, tx: &mut Tx| {
            if s.personal.saving.is_none() {
                tx.blur();
                if reload {
                    s.personal.review(item.clone());
                } else {
                    s.personal.open_followup(item.clone());
                }
            }
        },
    )
}

fn card_row(c: &Card, prefix: &str, k: &Kit) -> El {
    let id = c.id.clone();
    let key = format!("{prefix}/{id}");
    result_row(key, &gist(&c.text), &card_status(c), false, k).on_press(
        move |s: &mut State, tx: &mut Tx| {
            if s.personal.saving.is_none() {
                tx.blur();
                s.personal.heard();
                s.personal.card = Some(id.clone());
            }
        },
    )
}

/// What's still open from a request, to review under its answer.
pub(super) fn followups(s: &State, id: &str, k: &Kit) -> Vec<El> {
    let desk = &s.personal;
    let follow = desk
        .open()
        .filter(|f| f.turn.as_deref() == Some(id))
        .map(|f| review_row(f, "proposal", k));
    let cards = desk
        .cards()
        .filter(|c| c.turn == id)
        .map(|c| card_row(c, "card", k));
    follow.chain(cards).collect()
}

/// Everything else that's open, under the one shown, so work from requests
/// long gone from the chat can still be reached.
fn others(s: &State, shown: &str, k: &Kit) -> Option<El> {
    let rows: Vec<_> = s
        .personal
        .items()
        .into_iter()
        .filter_map(|item| match item {
            Item::FollowUp(f) if f.id != shown => Some(review_row(f, "review", k)),
            Item::Card(c) if c.id != shown => Some(card_row(c, "card", k)),
            _ => None,
        })
        .collect();
    (!rows.is_empty()).then(|| {
        col()
            .w_full()
            .child(heading("Also open", 2.0 * MARGIN, k).pt(4.0))
            .child(card(rows, k))
    })
}

/// Above the conversation: what's still open, if anything.
pub(super) fn summary(s: &State, k: &Kit) -> Option<El> {
    open_line(s, "followups", k)
}

/// The conversation is still to come from the server.
pub(super) fn loading(s: &State) -> bool {
    s.verified && s.personal.data.is_none() && s.personal.error.is_none()
}

/// By the composer: what's being prepared, or why the last call didn't work.
pub(super) fn progress(s: &State, k: &Kit) -> Option<El> {
    if matches!(s.personal.saving, Some(Write::Propose(_))) {
        return Some(note("Preparing follow-up…", k).role("status"));
    }
    let error = s.personal.error.as_ref()?;
    Some(note(error, k).role("status"))
}

pub(super) fn view(s: &State, top: f32, k: &Kit) -> El {
    let desk = &s.personal;
    let (title, body) = if let Some(id) = &desk.card {
        let now = desk.cards().find(|c| c.id == *id);
        let title = match now {
            Some(c) if c.kind == "memory" => "Memory",
            _ => "Page review",
        };
        (title, card_view(s, id, now, k))
    } else if let Some(item) = &desk.review {
        ("Follow-ups", review(s, item, k))
    } else if let (Some(rev), Some(p)) = (desk.memory_revision, &desk.data) {
        ("Memory", memory(s, p, rev, k))
    } else {
        let action = desk.data.as_ref().map(|_| {
            Button::new("Memory & brief")
                .variant(ButtonVariant::GhostMuted)
                .disabled(desk.saving.is_some())
                .on_press(|s: &mut State, tx: &mut Tx| {
                    tx.blur();
                    s.personal.edit_memory();
                })
                .build(k)
                .key("memory")
        });
        return titled("Chat", action, ask_view(s, k), top, k);
    };
    // A card may lie over something being edited.
    let over = desk.card.is_some() && (desk.review.is_some() || desk.memory_revision.is_some());
    let back = Button::new(if over { "Back" } else { "Back to chat" })
        .variant(ButtonVariant::GhostMuted)
        .disabled(desk.saving.is_some())
        .on_press(|s: &mut State, tx: &mut Tx| {
            tx.blur();
            s.personal.heard();
            if s.personal.card.take().is_none() {
                s.personal.leave_to(Leave::Chat);
            }
        })
        .build(k)
        .key("back-to-ask");
    let mut content = col().w_full().pt(4.0).pb(24.0);
    if let Some(error) = &desk.error {
        content = content.child(note(error, k).role("status"));
    }
    titled(
        title,
        Some(back),
        scroll("personal-scroll", content.child(body)),
        top,
        k,
    )
}

/// A memory suggestion, word for word, or a page review and its result.
/// `now` is how it stands; it may have been dealt with on another device.
fn card_view(s: &State, id: &str, now: Option<&Card>, k: &Kit) -> El {
    let d = &s.personal;
    let busy = d.saving.is_some();
    let mut body = col().w_full().gap(12.0);
    if let Some(c) = now {
        let memory = c.kind == "memory";
        let mut rows = vec![
            col()
                .w_full()
                .px(MARGIN)
                .py(14.0)
                .gap(4.0)
                .child(
                    text(card_status(c))
                        .font(k.ty.small_medium)
                        .color(if card_needs_you(c) {
                            k.c.warning.fg
                        } else {
                            k.c.text_muted
                        })
                        .wrap()
                        .role("status"),
                )
                .child(
                    text(c.text.clone())
                        .font(if memory { k.ty.body } else { k.ty.body_medium })
                        .color(k.c.text_base)
                        .wrap()
                        .selectable(true),
                ),
        ];
        if let Some(result) = c.result.as_ref().filter(|r| !r.is_empty()) {
            let result = if c.state == "ready" {
                Markdown::new(result.clone())
                    .selectable(true)
                    .render(&MarkdownStyle::from_kit(k))
            } else {
                text(result.clone())
                    .font(k.ty.body)
                    .color(k.c.text_base)
                    .wrap()
                    .selectable(true)
            };
            rows.push(col().w_full().px(MARGIN).py(14.0).child(result));
        }
        if let Some(page) = &c.source {
            let (space, id) = (personal_space(s), page.id.clone());
            rows.push(
                page_row(
                    format!("card-source/{}", c.id),
                    &format!("Open page · {}", page.title),
                    0,
                    Some(rune::icon(&glyphs::CHEVRON_RIGHT, 14.0).color(k.c.text_muted)),
                    k,
                )
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.show_page(space.clone(), id.clone(), tx)
                }),
            );
        }
        body = body.child(card(rows, k));
        let proposed = c.state == "proposed";
        // Adding to memory would leave words being typed there out of date.
        let editing = memory && proposed && d.memory_revision.is_some() && d.unsaved();
        let answering =
            memory && proposed && s.store.asks.iter().any(|a| a.turn.is_some() && a.waiting());
        if editing {
            body = body.child(note(MEMORY_EDITS, k));
        } else if answering {
            body = body.child(note(STILL_ANSWERING, k));
        } else if proposed && !memory {
            body = body.child(note(REVIEW_SCOPE, k));
        }
        let dismiss = c.clone();
        let mut actions = row()
            .w_full()
            .px(MARGIN)
            .items_center()
            .gap(8.0)
            .child(
                Button::new(card_dismiss(c))
                    .variant(ButtonVariant::GhostMuted)
                    .disabled(busy)
                    .on_press(move |s: &mut State| {
                        if dismiss.state == "ready" {
                            s.personal.confirm();
                        } else {
                            s.decide_card(dismiss.clone(), "dismiss");
                        }
                    })
                    .build(k)
                    .key("card-dismiss"),
            )
            .child(el().grow(1.0));
        if proposed {
            let accept = c.clone();
            actions = actions.child(
                Button::new(if busy { "Saving…" } else { card_accept(c) })
                    .variant(ButtonVariant::Contrast)
                    .disabled(busy || editing || answering || (!memory && c.source.is_none()))
                    .on_press(move |s: &mut State| s.decide_card(accept.clone(), "accept"))
                    .build(&main_action(k))
                    .key("card-accept"),
            );
        }
        body = body.child(actions);
    } else {
        body = body.child(note("This is no longer open.", k).role("status"));
    }
    body.children(others(s, id, k))
}

fn personal_space(s: &State) -> String {
    s.store
        .spaces
        .iter()
        .find(|e| e.space.kind == "personal")
        .map_or_else(|| "personal".to_owned(), |e| e.space.id.clone())
}

fn review(s: &State, f: &FollowUp, k: &Kit) -> El {
    let d = &s.personal;
    let current = d.open().find(|now| now.id == f.id);
    let stale = current.is_none_or(|now| now.revision != f.revision);
    let busy = d.saving.is_some();
    let mut body = col().w_full().gap(12.0);
    let page = |id: &str, label: &str| {
        let space = personal_space(s);
        let id = id.to_owned();
        let name = format!("{label} · {}", page_title(s, &space, &id));
        page_row(
            format!("follow-page/{id}"),
            &name,
            0,
            Some(rune::icon(&glyphs::CHEVRON_RIGHT, 14.0).color(k.c.text_muted)),
            k,
        )
        .on_press(move |s: &mut State, tx: &mut Tx| s.show_page(space.clone(), id.clone(), tx))
    };
    let mut rows = vec![
        col()
            .w_full()
            .px(MARGIN)
            .py(14.0)
            .gap(4.0)
            .child(
                text(status(f))
                    .font(k.ty.small_medium)
                    .color(k.c.text_muted),
            )
            .child(
                text(f.title.clone())
                    .font(k.ty.body_medium)
                    .color(k.c.text_base)
                    .wrap(),
            ),
        page(&f.page, "Open page"),
    ];
    if let Some(source) = f.source.as_ref().filter(|id| **id != f.page) {
        rows.push(page(source, "Source"));
    }
    body = body.child(card(rows, k));
    if stale {
        body = body.child(
            note(
                "This follow-up changed elsewhere. Copy any edits before reloading.",
                k,
            )
            .role("alert"),
        );
    }
    {
        let due = TextInput::new(&d.due)
            .label("Due in Sydney")
            .placeholder("Tomorrow 09:00")
            .on_edit(|s: &mut State| &mut s.personal.due)
            .read_only(busy || stale)
            .on_submit(|_: &mut State, tx: &mut Tx| tx.blur())
            .plain()
            .build(k)
            .key("follow-due")
            .w_full();
        let draft = TextArea::new(&d.draft)
            .label("Draft")
            .placeholder("Optional draft")
            .on_edit(|s: &mut State| &mut s.personal.draft)
            .read_only(busy || stale)
            .auto_grow(2, 8)
            .wrap_anywhere()
            .plain()
            .width(None)
            .build(k)
            .key("follow-draft")
            .w_full();
        body = body.child(card(
            vec![
                labelled("Due · Sydney", due, k),
                labelled("Draft", draft, k),
            ],
            k,
        ));
    }
    if stale {
        if let Some(now) = current {
            body = body.child(card(vec![review_row(now, "reload", k)], k));
        }
    } else {
        let too_long = d.draft.text.encode_utf16().count() > 4000;
        if too_long {
            body = body.child(note("Keep the draft to 4000 characters.", k).role("alert"));
        }
        let reschedule =
            matches!(f.state.as_str(), "scheduled" | "due") && d.due.text.trim() != f.due;
        let save = Button::new(if busy {
            "Saving…"
        } else if reschedule {
            "Reschedule"
        } else {
            "Save"
        })
        .variant(ButtonVariant::Contrast)
        .disabled(busy || too_long || d.due.text.trim().is_empty())
        .on_press(|s: &mut State, tx: &mut Tx| {
            tx.blur();
            s.decide("save");
        })
        .build(&main_action(k))
        .key("follow-save");
        let cancel = Button::new("Cancel")
            .variant(ButtonVariant::GhostMuted)
            .disabled(busy)
            .on_press(|s: &mut State, tx: &mut Tx| {
                tx.blur();
                s.personal.confirm();
            })
            .build(k)
            .key("follow-cancel");
        let mut actions = row()
            .w_full()
            .px(MARGIN)
            .items_center()
            .gap(8.0)
            .child(cancel)
            .child(el().grow(1.0));
        if matches!(f.state.as_str(), "scheduled" | "due") {
            actions = actions.child(
                Button::new("Done")
                    .disabled(busy)
                    .on_press(|s: &mut State, tx: &mut Tx| {
                        tx.blur();
                        s.decide("done");
                    })
                    .build(k)
                    .key("follow-done")
                    .label("Mark to-do done"),
            );
        }
        body = body.child(actions.child(save));
    }
    body.children(others(s, &f.id, k))
}

fn labelled(label: &str, field: El, k: &Kit) -> El {
    col()
        .w_full()
        .pt(12.0)
        .pb(4.0)
        .px(MARGIN - 8.0)
        .child(
            text(label.to_owned())
                .font(k.ty.small_medium)
                .color(k.c.text_muted)
                .pl(8.0),
        )
        .child(field)
}

/// Where what's in memory came from, for what was suggested in the chat.
fn provenance(s: &State, p: &Personal, k: &Kit) -> Option<El> {
    let space = personal_space(s);
    let rows: Vec<_> = p
        .cards
        .iter()
        .filter(|c| card_remembered(c, &p.memory))
        .map(|c| {
            let key = format!("remembered/{}", c.id);
            let asked = s.store.asks.iter().find(|a| a.id == c.turn);
            let from = asked.map_or_else(
                || "From an earlier chat".to_owned(),
                |a| format!("From “{}”", gist(&a.text)),
            );
            let Some(page) = &c.source else {
                return col()
                    .key(key)
                    .w_full()
                    .px(MARGIN)
                    .py(10.0)
                    .child(
                        text(c.text.clone())
                            .font(k.ty.body)
                            .color(k.c.text_base)
                            .wrap(),
                    )
                    .child(text(from).font(k.ty.small).color(k.c.text_muted).wrap());
            };
            let (space, id) = (space.clone(), page.id.clone());
            let what = format!("{from} · {}", page.title);
            result_row(key, &c.text, &what, false, k).on_press(move |s: &mut State, tx: &mut Tx| {
                s.show_page(space.clone(), id.clone(), tx)
            })
        })
        .collect();
    (!rows.is_empty()).then(|| {
        col()
            .w_full()
            .child(heading("Saved from chat", 2.0 * MARGIN, k).pt(4.0))
            .child(card(rows, k))
    })
}

fn memory(s: &State, p: &Personal, revision: u32, k: &Kit) -> El {
    let d = &s.personal;
    let busy = d.saving.is_some();
    let count = d.memory.text.encode_utf16().count();
    let edit = TextArea::new(&d.memory)
        .label("Private memory")
        .placeholder("What should Guillam remember?")
        .auto_grow(4, 10)
        .wrap_anywhere()
        .plain()
        .width(None)
        .read_only(busy)
        .on_edit(|s: &mut State| &mut s.personal.memory)
        .build(k)
        .key("memory-text")
        .w_full();
    let mut body = col()
        .w_full()
        .gap(12.0)
        .child(card(vec![labelled("Private memory", edit, k)], k));
    if revision != p.revision {
        body = body
            .child(note(
                "Memory changed elsewhere. Reload to replace this edit.",
                k,
            ))
            .child(
                Button::new("Reload")
                    .on_press(|s: &mut State| s.personal.edit_memory())
                    .build(k)
                    .key("memory-reload")
                    .mx(MARGIN),
            );
    } else {
        let clear = Button::new("Clear")
            .variant(ButtonVariant::GhostMuted)
            .disabled(busy || p.memory.is_empty())
            .on_press(|s: &mut State, tx: &mut Tx| {
                tx.blur();
                s.personal.confirm();
            })
            .build(k)
            .key("memory-clear");
        let save = Button::new(if busy { "Saving…" } else { "Save" })
            .variant(ButtonVariant::Contrast)
            .disabled(busy || count > 4000 || d.memory.text.trim() == p.memory)
            .on_press(|s: &mut State, tx: &mut Tx| {
                tx.blur();
                let value = s.personal.memory.text.trim().to_owned();
                if value.is_empty() {
                    s.personal.confirm();
                } else {
                    s.save_memory(value);
                }
            })
            .build(&main_action(k))
            .key("memory-save");
        body = body.child(
            row()
                .w_full()
                .px(MARGIN)
                .items_center()
                .gap(12.0)
                .child(clear)
                .child(el().grow(1.0))
                .child(
                    text(format!("{count} / 4000"))
                        .font(k.ty.small)
                        .color(k.c.text_muted),
                )
                .child(save),
        );
    }
    let enabled = p.weekly;
    let toggle = Switch::new(enabled)
        .key("weekly")
        .label("Weekly brief")
        .hide_label()
        .control_size(ControlSize::Large)
        .flat()
        .disabled(busy)
        .on_toggle(move |s: &mut State| {
            s.personal_request(Some(Write::Weekly), move |api| api.weekly(!enabled));
        })
        .build(k);
    let mut weekly = vec![
        row()
            .w_full()
            .px(MARGIN)
            .py(14.0)
            .gap(12.0)
            .items_center()
            .child(
                col()
                    .grow(1.0)
                    .min_w(0.0)
                    .gap(4.0)
                    .child(
                        text("Weekly brief")
                            .font(k.ty.body_medium)
                            .color(k.c.text_base),
                    )
                    .child(
                        text("Mondays · 9 am Sydney")
                            .font(k.ty.small)
                            .color(k.c.text_muted)
                            .wrap(),
                    ),
            )
            .child(toggle),
    ];
    if let Some(brief) = p.brief.as_ref().filter(|_| p.weekly) {
        weekly.push(
            col().w_full().px(MARGIN).py(14.0).child(
                text(brief.clone())
                    .font(k.ty.ui)
                    .color(k.c.text_base)
                    .wrap()
                    .selectable(true),
            ),
        );
    }
    body.children(provenance(s, p, k))
        .child(card(weekly, k).mt(12.0))
}

/// A suggestion or review in each state. Those made by `b` and `c` show under
/// those requests in the sample chat; the rest are from requests before it.
fn sample_cards() -> Vec<Card> {
    let garden = ("pg_garden", "Garden");
    let beds = ("pg_beds", "Raised beds");
    let card =
        |id: &str, kind: &str, state: &str, text: &str, turn: &str, page: (&str, &str)| Card {
            id: id.into(),
            kind: kind.into(),
            state: state.into(),
            text: text.into(),
            turn: turn.into(),
            revision: 1,
            source: Some(api::PageRef {
                id: page.0.into(),
                title: page.1.into(),
            }),
            ..Default::default()
        };
    vec![
        card("nursery-calls", "memory", "proposed", "I’d rather ring the nursery than email them.", "c", garden),
        card("soil", "review", "proposed", "Is there enough soil on order for both beds?", "c", garden),
        card("gravel", "review", "running", "Does the gravel layer suit tomatoes?", "b", beds),
        Card {
            due: Some("2027-01-09 07:00".into()),
            ..card("saturday", "review", "queued", "What’s left to do before the soil arrives?", "earlier", garden)
        },
        Card {
            result: Some("You’ve recorded the depth, “40 cm”, and the gravel layer. Two things are missing:\n\n- Which way the beds face\n- How you’ll water them".into()),
            ..card("gaps", "review", "ready", "What have I forgotten about the beds?", "earlier", beds)
        },
        Card {
            result: Some("The page changed or is unavailable. Ask for a fresh review.".into()),
            ..card("lemon", "review", "changed", "When should I prune the lemon tree?", "earlier", garden)
        },
        Card {
            result: Some("Guillam couldn’t finish the review. Ask again to retry.".into()),
            ..card("seeds", "review", "failed", "Which seeds can go in now?", "earlier", garden)
        },
        card("saturdays", "memory", "saved", "Keep Saturdays free for the garden.", "earlier", garden),
    ]
}

pub(super) fn sample_needs(s: &mut State) {
    sample(s);
    sample_session(s, Arc::new(Api::unreachable()));
    let follow = |id: &str, title: &str, state: &str, due: &str, draft: &str| FollowUp {
        id: id.into(),
        page: "pg_garden".into(),
        todo: id.into(),
        title: title.into(),
        draft: draft.into(),
        due: due.into(),
        state: state.into(),
        revision: 1,
        ..Default::default()
    };
    s.personal.data = Some(Personal {
        followups: vec![
            follow("nursery", "Confirm delivery with the nursery", "due", "2027-01-04 09:00", "Hi Sam, can you still deliver the soil on Saturday morning?"),
            follow("stakes", "Pick up stakes and twine", "proposed", "2027-01-05 11:30", ""),
            follow("d", "Prune the lemon tree", "scheduled", "2027-01-09 08:00", ""),
        ],
        memory: "I live in Sydney. I’m growing vegetables in two raised beds.\nKeep Saturdays free for the garden.".into(),
        weekly: true,
        brief: Some("4 Jan · 2 open\nGarden: Prune the lemon tree\nTo-dos: Renew passport".into()),
        cards: sample_cards(),
        ..Default::default()
    });
    for todo in &mut s.store.todos {
        todo.at = Some(Place {
            space: "sp_personal".into(),
            page: todo
                .topic
                .as_ref()
                .map_or_else(|| "pg_todos".into(), |t| t.page.clone()),
        });
        todo.checked = todo.done;
    }
}

/// The conversation with a follow-up, a memory and page reviews under the
/// requests they came from.
pub(super) fn sample_proposal(s: &mut State) {
    sample_asks(s);
    s.store.asks.pop();
    let latest = s.store.asks.last_mut().unwrap();
    latest.text = "Remind me to ring the nursery on Thursday at 9am. Remember my contact preference from Garden and review the soil order.".into();
    let turn = latest.turn.as_mut().unwrap();
    turn.answer = Some("Check the date, preference and question before I go ahead.".into());
    turn.changes.clear();
    s.personal.data = Some(Personal {
        followups: vec![FollowUp {
            id: "nursery".into(),
            page: "pg_garden".into(),
            todo: "nursery".into(),
            title: "Ring the nursery by Thursday".into(),
            due: "2027-01-07 09:00".into(),
            state: "proposed".into(),
            revision: 1,
            turn: Some("c".into()),
            ..Default::default()
        }],
        cards: sample_cards(),
        ..Default::default()
    });
}

pub(super) fn sample_review(s: &mut State) {
    sample_needs(s);
    s.tab = Tab::Ask;
    let f = s.personal.open().next().unwrap().clone();
    s.personal.review(f);
}

pub(super) fn sample_memory(s: &mut State) {
    sample_needs(s);
    s.tab = Tab::Ask;
    s.personal.edit_memory();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn history_replaces_accepted_requests_without_losing_the_outbox() {
        let pending = |id: &str| Ask {
            id: id.into(),
            text: id.into(),
            at: String::new(),
            turn: None,
            error: None,
        };
        let request = |id: &str| Request {
            id: id.into(),
            text: id.into(),
            at: String::new(),
            turn: Turn {
                status: "done".into(),
                answer: Some("Done".into()),
                sources: vec![],
                changes: vec![],
            },
        };
        let mut local = vec![pending("accepted"), pending("offline")];
        history(&mut local, vec![request("accepted"), request("mac")]);
        assert_eq!(
            local
                .iter()
                .map(|a| (&*a.id, a.waiting()))
                .collect::<Vec<_>>(),
            [("mac", false), ("accepted", false), ("offline", true)]
        );
    }

    #[test]
    fn only_actionable_follow_ups_interrupt_capture() {
        for state in [
            "done",
            "cancelled",
            "scheduled",
            "proposed",
            "due",
            "changed",
        ] {
            let f = FollowUp {
                state: state.into(),
                ..Default::default()
            };
            assert_eq!(
                actionable(&f),
                matches!(state, "proposed" | "due" | "changed")
            );
            assert_eq!(active(&f), !matches!(state, "done" | "cancelled"));
        }
    }

    #[test]
    fn refresh_preserves_the_revision_actually_reviewed_and_ignores_old_results() {
        let mut s = init();
        sample_review(&mut s);
        s.personal.draft = TextEdit::new("Editing");
        let mut updated = s.personal.data.clone().unwrap();
        updated.followups[0].revision = 2;
        s.personal.serial = 2;
        s.received_personal(2, Ok(updated));
        s.received_personal(1, Ok(Personal::default()));
        assert_eq!(s.personal.open().next().unwrap().revision, 2);
        assert_eq!(s.personal.review.as_ref().unwrap().revision, 1);
        assert_eq!(s.personal.draft.text, "Editing");
    }

    #[test]
    fn bring_back_requires_a_synced_personal_block() {
        let mut s = init();
        sample_needs(&mut s);
        let can = |s: &State| {
            let t = &s.store.todos[0];
            s.can_bring_back(&t.key(), &t.text)
        };
        assert!(can(&s));
        s.store.todos[0].id = "a.0".into();
        assert!(!can(&s));
        s.store.todos[0].id = "a".into();
        s.store.todos[0].at.as_mut().unwrap().space = "sp_team".into();
        assert!(!can(&s));
        s.store.todos[0].at = None;
        assert!(!can(&s));
    }

    /// Draws the app, tall enough to hold all of a screen.
    fn runtime(s: State) -> rune::Runtime<State> {
        let env = rune::Env::new(false, 2.0);
        let mut rt = rune::Runtime::new(s, crate::phone::view, (390.0, 3000.0), env);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        rt
    }

    #[test]
    fn a_card_opens_over_a_memory_edit_and_doesnt_cost_it() {
        let mut s = init();
        sample_memory(&mut s);
        // Two follow-ups and five cards: two suggested, ready, changed, failed.
        assert_eq!(s.personal.count(), 7);
        let clean = s.personal.memory.text.clone();
        s.personal.memory = TextEdit::new("My edit");
        s.personal.card = Some("nursery-calls".into());
        let mut rt = runtime(s);
        assert!(rt.find("card-accept").is_some() && rt.find("memory-text").is_none());
        // Work from requests long gone is under it. What's saved isn't.
        assert!(rt.find("card/gaps").is_some() && rt.find("review/nursery").is_some());
        assert!(rt.find("card/saturdays").is_none());

        // Dealt with, from whatever was being typed: that's all still there.
        let mut latest = rt.state.personal.data.clone().unwrap();
        latest.revision += 1;
        latest.cards.retain(|c| c.id != "nursery-calls");
        for (typed, after) in [("My edit", "My edit"), (&*clean, "Memory now")] {
            latest.memory = "Memory now".into();
            let latest = latest.clone();
            rt.update(|s, _| {
                s.personal.card = Some("nursery-calls".into());
                s.personal.memory = TextEdit::new(typed.to_owned());
                s.personal.data.as_mut().unwrap().memory = clean.clone();
                s.personal.saving = Some(Write::Card);
                let n = s.personal.serial;
                s.received_personal(n, Ok(latest));
            });
            assert!(rt.state.personal.card.is_none());
            assert_eq!(rt.state.personal.memory.text, after);
        }
        rt.frame(1.0 / 60.0);
        assert!(rt.find("memory-text").is_some());
    }

    #[test]
    fn a_started_review_stays_open_and_follows_its_state() {
        let mut s = init();
        sample_proposal(&mut s);
        s.personal.card = Some("soil".into());
        let mut rt = runtime(s);
        for (state, accept) in [("queued", false), ("ready", false), ("proposed", true)] {
            let mut latest = rt.state.personal.data.clone().unwrap();
            let card = latest.cards.iter_mut().find(|c| c.id == "soil").unwrap();
            card.state = state.into();
            rt.update(|s, _| {
                s.personal.saving = Some(Write::Card);
                let n = s.personal.serial;
                s.received_personal(n, Ok(latest));
            });
            rt.frame(1.0 / 60.0);
            assert_eq!(rt.state.personal.card.as_deref(), Some("soil"));
            assert!(rt.find("card-source/soil").is_some() && rt.find("card-dismiss").is_some());
            assert_eq!(rt.find("card-accept").is_some(), accept, "{state}");
        }
    }

    #[test]
    fn why_a_card_was_refused_outlasts_the_read_that_follows() {
        let mut s = init();
        sample_proposal(&mut s);
        let latest = s.personal.data.clone().unwrap();
        s.personal.card = Some("soil".into());
        s.personal.saving = Some(Write::Card);
        let n = s.personal.serial;
        s.received_personal(n, Err(api::Error::Conflict("Too late".into())));
        let said = s.personal.error.clone();
        assert!(said.is_some());
        let n = s.personal.serial;
        s.received_personal(n, Ok(latest));
        assert_eq!(s.personal.error, said);
        assert_eq!(s.personal.card.as_deref(), Some("soil"));
        s.personal.go(Leave::Chat);
        assert!(s.personal.error.is_none());
    }

    #[test]
    fn leaving_unsaved_edits_asks_first() {
        let mut s = init();
        sample_review(&mut s);
        let d = &mut s.personal;
        let other = d.open().nth(1).unwrap().clone();
        let first = d.review.clone().unwrap();
        d.draft = TextEdit::new("Editing");
        d.leave_to(Leave::Chat);
        assert!(d.confirming && d.review.is_some());
        assert_eq!(d.confirmation().unwrap().2, "Discard");
        d.confirming = false;
        // Opening the one being edited goes back to the edits.
        d.card = Some("soil".into());
        d.open_followup(first);
        assert!(!d.confirming && d.card.is_none());
        assert_eq!(d.draft.text, "Editing");
        // Kept, then asked about cancelling: that's what is confirmed.
        d.confirm();
        assert_eq!(d.confirmation().unwrap().2, "Cancel follow-up");
        d.open_followup(other.clone());
        s.confirm_personal();
        assert_eq!(s.personal.review.as_ref().unwrap().id, other.id);
        s.personal.leave_to(Leave::Chat);
        assert!(s.personal.review.is_none());
    }
}

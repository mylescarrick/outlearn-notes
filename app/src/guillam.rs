//! The chat beside the page. The server owns the conversation and follow-ups;
//! the window keeps only the last answer, what's being written and unsaved edits.

use rune::{El, LiveRegion, ScrollSpec, TextEdit, Tx, col, el, row, text};
use rune_kit::{
    Button, ButtonVariant, ControlSize, Dialog, Kit, Markdown, Switch, TextArea, TextInput, glyphs,
};

use crate::api::{self, Api, Card, FollowUp, Personal, Request, Turn};
use crate::{Load, Msg, State};

/// Older requests stay out of the tree until asked for: each keystroke in the
/// composer rebuilds the Markdown of those shown.
const RECENT: usize = 12;
/// The widest a line of chat gets, however wide its side is.
const COLUMN: f32 = 680.0;

pub(super) struct Panel {
    view: View,
    data: Option<Personal>,
    ask: TextEdit,
    /// Re-use the operation ID if the connection dropped after sending.
    sent: Option<(String, String)>,
    /// `sent` has left the composer and shows in the conversation, until the
    /// server has it or the person takes it back to edit.
    out: bool,
    review: Option<Review>,
    /// The follow-up last decided on, so only its own edits close with it.
    decided: String,
    /// Show the requests before the recent ones, and finished follow-ups.
    history: bool,
    finished: bool,
    memory: Option<(u32, TextEdit)>,
    confirm: Option<Confirm>,
    error: Option<String>,
    serial: u64,
    work: Option<Work>,
    next: Option<f64>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum View {
    Chat,
    FollowUps,
    Memory,
}

struct Review {
    item: FollowUp,
    due: TextEdit,
    draft: TextEdit,
    /// Where Edit was pressed, to go back to.
    from: View,
}

enum Confirm {
    Cancel(Box<FollowUp>),
    Dismiss(Box<Card>),
    Forget(u32),
}

#[derive(Clone, Copy, PartialEq)]
enum Work {
    Refresh,
    Watch,
    Ask,
    Undo,
    Decide,
    Done,
    Memory,
    Weekly,
    Card,
}

pub(super) enum Reply {
    Snapshot(Personal),
    Turn(String, Turn),
}

impl Panel {
    pub fn new() -> Self {
        Self {
            view: View::Chat,
            data: None,
            ask: TextEdit::default(),
            sent: None,
            out: false,
            review: None,
            decided: String::new(),
            history: false,
            finished: false,
            memory: None,
            confirm: None,
            error: None,
            serial: 0,
            work: None,
            next: None,
        }
    }

    fn writing(&self) -> bool {
        !matches!(self.work, None | Some(Work::Refresh | Work::Watch))
    }

    /// How many follow-ups, suggestions and page reviews need the person.
    pub fn count(&self) -> usize {
        self.data.as_ref().map_or(0, |d| {
            d.followups.iter().filter(|f| needs_you(f)).count()
                + d.cards.iter().filter(|c| card_needs_you(c)).count()
        })
    }

    /// The memory editor holds words the server doesn't have.
    fn memory_unsaved(&self) -> bool {
        match (&self.memory, &self.data) {
            (Some((_, edit)), Some(d)) => edit.text != d.memory,
            _ => false,
        }
    }

    /// Opens a follow-up to edit, or goes back to the edits already open.
    fn edit(&mut self, item: FollowUp) {
        let from = std::mem::replace(&mut self.view, View::FollowUps);
        if self.review.is_none() {
            self.review = Some(Review {
                due: TextEdit::new(item.due.clone()),
                draft: TextEdit::new(item.draft.clone()),
                item,
                from,
            });
        }
    }

    fn close_review(&mut self) {
        if let Some(r) = self.review.take()
            && self.view == View::FollowUps
        {
            self.view = r.from;
        }
    }
}

fn needs_you(f: &FollowUp) -> bool {
    matches!(f.state.as_str(), "proposed" | "due" | "changed")
}

pub(super) fn card_needs_you(c: &Card) -> bool {
    matches!(
        c.state.as_str(),
        "proposed" | "ready" | "changed" | "failed"
    )
}

/// A page review that should have news soon. One set for later doesn't yet.
pub(super) fn card_working(c: &Card) -> bool {
    c.state == "running" || (c.state == "queued" && c.due.is_none())
}

/// A suggestion that was saved and is still in memory as it was. Once it's
/// corrected or removed there, the old words shouldn't show again.
pub(super) fn card_remembered(c: &Card, memory: &str) -> bool {
    let words = c.text.trim();
    c.kind == "memory"
        && c.state == "saved"
        && !words.is_empty()
        && memory.lines().any(|l| l == words)
}

pub(super) fn card_status(c: &Card) -> String {
    let due = c.due.as_deref().map(crate::followup_time);
    let state = match (c.state.as_str(), due) {
        ("proposed", Some(due)) if c.weeks.is_some() => format!("Starts {due}"),
        ("proposed", Some(due)) => format!("Suggested for {due}"),
        ("proposed", None) => "Suggested".into(),
        ("queued", Some(due)) => format!("Scheduled for {due}"),
        ("queued", None) => "Starting soon".into(),
        ("running", _) => "Reviewing…".into(),
        ("ready", Some(due)) => format!("Ready · {due}"),
        ("ready", _) => "Ready".into(),
        ("changed", _) => "Source changed".into(),
        ("failed", _) => "Failed".into(),
        ("saved", _) => "Saved".into(),
        _ => "Waiting".into(),
    };
    let kind = if c.kind == "memory" {
        "Memory"
    } else {
        "Page review"
    };
    if let Some(weeks) = c
        .weeks
        .filter(|_| matches!(c.state.as_str(), "queued" | "running"))
    {
        return format!("Weekly · {weeks} left · {state}");
    }
    format!("{kind} · {state}")
}

/// What approving a suggestion does.
pub(super) fn card_accept(c: &Card) -> &'static str {
    match (c.kind.as_str(), &c.due) {
        ("memory", _) => "Save to memory",
        (_, Some(_)) => "Schedule review",
        _ => "Start review",
    }
}

pub(super) fn card_dismiss(c: &Card) -> &'static str {
    match c.state.as_str() {
        "queued" | "running" if c.weeks.is_some() => "Stop series",
        "queued" | "running" => "Cancel review",
        _ => "Dismiss",
    }
}

/// What starting a page review lets happen.
pub(super) fn review_scope(c: &Card) -> String {
    let pages = if c.additional.is_empty() {
        "this page".into()
    } else {
        format!("these {} pages", 1 + c.additional.len())
    };
    if let Some(weeks) = c.weeks {
        format!(
            "{weeks} weekly reviews. Workers AI reads the latest version of {pages} each time. Each review may cost money. It can’t make changes."
        )
    } else {
        format!("Workers AI will read {pages} once. This may cost money. It can’t make changes.")
    }
}

/// Why a suggestion can't be saved over memory edits still being typed. Saving
/// those by hand clears every suggestion waiting, so its words would be lost.
pub(super) const MEMORY_EDITS: &str = "You have unsaved memory edits. Saving them clears this suggestion, so copy it in first if you want it.";
/// Memory can't change in the middle of an answer.
pub(super) const STILL_ANSWERING: &str = "You can save this once Guillam finishes answering.";

/// The start of something long, on one line.
pub(super) fn gist(words: &str) -> String {
    let words = words.trim();
    let line = words.lines().next().unwrap_or_default();
    let short: String = line.chars().take(80).collect();
    if short.len() < words.len() {
        format!("{}…", short.trim_end())
    } else {
        short
    }
}

impl State {
    /// Writes are serial. A write can overtake a slow read, never the other
    /// way round. Signing out replaces the whole message channel.
    fn personal_call(
        &mut self,
        work: Work,
        call: impl FnOnce(&Api) -> Result<Reply, api::Error> + Send + 'static,
    ) {
        let p = &mut self.guillam;
        if self.api.is_none() || p.writing() {
            return;
        }
        p.serial += 1;
        let serial = p.serial;
        p.work = Some(work);
        p.error = None;
        p.next = None;
        self.call(move |api| Msg::Guillam(serial, call(api)));
    }

    pub(super) fn refresh_guillam(&mut self) {
        self.personal_call(Work::Refresh, |api| api.personal().map(Reply::Snapshot));
    }

    pub(super) fn guillam_poll(&mut self, clock: f64, tx: &mut Tx) -> bool {
        let p = &mut self.guillam;
        if self.api.is_none() || p.work.is_some() || p.error.is_some() {
            return false;
        }
        let running = p
            .data
            .as_ref()
            .and_then(|d| d.turns.iter().find(|r| r.turn.status == "running"));
        let wait = if running.is_some() {
            1.0
        } else if p.data.iter().flat_map(|d| &d.cards).any(card_working) {
            5.0
        } else {
            30.0
        };
        let next = *p.next.get_or_insert(clock + wait);
        if next > clock {
            tx.wake_at(next);
            return false;
        }
        if let Some(r) = running {
            let id = r.id.clone();
            self.personal_call(Work::Watch, move |api| {
                Ok(Reply::Turn(id.clone(), api.turn(&id)?))
            });
        } else {
            self.refresh_guillam();
        }
        true
    }

    /// Sends what's in the composer. It shows in the conversation at once, and
    /// stays there, with its operation ID, if the server can't be reached.
    fn send_ask(&mut self, tx: &mut Tx) {
        let p = &mut self.guillam;
        let question = p.ask.text.trim().to_owned();
        if p.writing()
            || p.out
            || p.data.is_none()
            || question.is_empty()
            || question.encode_utf16().count() > 4000
        {
            return;
        }
        let id = p
            .sent
            .as_ref()
            .filter(|(_, text)| *text == question)
            .map_or_else(api::todo_id, |(id, _)| id.clone());
        p.sent = Some((id, question));
        p.out = true;
        p.ask = crate::focused("");
        self.post_ask();
        tx.focus("ask", false);
        tx.scroll_to_bottom("chat-scroll");
    }

    fn post_ask(&mut self) {
        let Some((id, question)) = self.guillam.sent.clone() else {
            return;
        };
        self.personal_call(Work::Ask, move |api| {
            Ok(Reply::Turn(id.clone(), api.ask(&id, &question)?))
        });
    }

    /// Takes a request that didn't send back to the composer, above anything
    /// typed since. Unchanged, it goes again under the same ID.
    fn recall_ask(&mut self, tx: &mut Tx) {
        let p = &mut self.guillam;
        let Some((_, question)) = p.sent.as_ref().filter(|_| p.out && !p.writing()) else {
            return;
        };
        let since = p.ask.text.trim();
        let text = if since.is_empty() {
            question.clone()
        } else {
            format!("{question}\n\n{since}")
        };
        p.ask = crate::focused(&text);
        p.out = false;
        tx.focus("ask", false);
    }

    /// Puts words in the composer for the person to finish and send.
    fn start_ask(&mut self, text: &str, tx: &mut Tx) {
        self.guillam.view = View::Chat;
        self.guillam.ask = crate::focused(text);
        tx.focus("ask", false);
    }
    fn undo_turn(&mut self, id: String) {
        self.personal_call(Work::Undo, move |api| {
            Ok(Reply::Turn(id.clone(), api.undo(&id)?))
        });
    }

    fn decide(&mut self, item: FollowUp, action: &'static str) {
        let work = if action == "done" {
            Work::Done
        } else {
            Work::Decide
        };
        if !self.guillam.writing() {
            self.guillam.decided = item.id.clone();
        }
        self.personal_call(work, move |api| {
            api.decide(&item.id, item.revision, action, &item.due, &item.draft)
                .map(Reply::Snapshot)
        });
    }

    /// Approves (`accept`) or puts away (`dismiss`) a card as it was shown.
    fn decide_card(&mut self, card: Card, action: &'static str) {
        self.personal_call(Work::Card, move |api| {
            api.card(&card, action).map(Reply::Snapshot)
        });
    }

    fn save_memory(&mut self, revision: u32, value: String) {
        self.personal_call(Work::Memory, move |api| {
            api.memory(revision, &value).map(Reply::Snapshot)
        });
    }

    pub(super) fn guillam_reply(&mut self, serial: u64, result: Result<Reply, api::Error>) {
        let p = &mut self.guillam;
        if serial != p.serial {
            return;
        }
        let Some(work) = p.work.take() else { return };
        match result {
            Err(e) => {
                // A session from before Personal may still read and edit pages.
                p.error = Some(match e {
                    api::Error::Other(_) => {
                        "Couldn't reach Guillam. Check your connection and try again.".into()
                    }
                    _ => e.to_string(),
                });
            }
            Ok(Reply::Snapshot(data)) => {
                if let Some((id, question)) = &p.sent
                    && data.turns.iter().any(|r| r.id == *id)
                {
                    // Taken back to edit, but it had arrived after all.
                    if !p.out && p.ask.text.trim() == question {
                        p.ask = TextEdit::default();
                    }
                    p.sent = None;
                    p.out = false;
                }
                // An editor nobody has typed in closes when a suggestion is
                // added to memory, rather than going stale.
                let added = work == Work::Card
                    && !p.memory_unsaved()
                    && p.memory
                        .as_ref()
                        .is_some_and(|(base, _)| *base != data.revision);
                if work == Work::Memory || added {
                    p.memory = None;
                }
                if matches!(work, Work::Decide | Work::Done)
                    && p.review.as_ref().is_some_and(|r| r.item.id == p.decided)
                {
                    p.close_review();
                }
                p.data = Some(data);
                if work == Work::Done {
                    self.personal_pages();
                }
            }
            Ok(Reply::Turn(id, turn)) => {
                let finished = turn.status != "running";
                let changed = !turn.changes.is_empty();
                let sent = p.sent.take_if(|(sent, _)| *sent == id);
                if sent.is_some() {
                    p.out = false;
                }
                let data = p.data.get_or_insert_default();
                if let Some(r) = data.turns.iter_mut().find(|r| r.id == id) {
                    r.turn = turn;
                } else if let Some((_, text)) = sent {
                    data.turns.insert(
                        0,
                        Request {
                            id,
                            text,
                            at: String::new(),
                            turn,
                        },
                    );
                }
                if finished {
                    if changed {
                        self.personal_pages();
                    }
                    // Pick up proposals, the server's date, and changes to memory.
                    self.refresh_guillam();
                }
            }
        }
    }

    fn personal_space(&self) -> Option<&str> {
        let Load::Ready(spaces) = &self.spaces else {
            return None;
        };
        spaces
            .iter()
            .find(|s| s.kind == "personal")
            .map(|s| s.id.as_str())
    }

    fn personal_pages(&mut self) {
        let Some(space) = self.personal_space().map(str::to_owned) else {
            return;
        };
        if self.home.as_ref().is_some_and(|h| h.space == space) {
            self.load_home();
            return;
        }
        self.load_pages(space.clone());
        if let Some(Load::Ready(page)) = &self.page
            && self.shown(&space, &page.id)
            && self.saving == 0
            && !self.pending()
        {
            let (id, before) = (page.id.clone(), page.updated_at.clone());
            self.call(move |api| {
                let result = api.page(&space, &id);
                Msg::ChangedPage(space, before, result)
            });
        }
    }

    fn personal_source(&mut self, id: &str) {
        if let Some(space) = self.personal_space().map(str::to_owned) {
            // Use the same save-before-navigation path as a page link.
            self.finish_edit();
            self.open_due = Some((space, id.to_owned()));
        } else {
            self.guillam.error =
                Some("Your personal Space hasn't loaded. Reload and try again.".into());
        }
    }
}

fn button(label: &str) -> Button {
    Button::new(label)
        .control_size(ControlSize::Small)
        .variant(ButtonVariant::GhostMuted)
}

fn heading(label: impl Into<String>, k: &Kit) -> El {
    text(label.into())
        .role("heading")
        .font(k.ty.body_medium)
        .color(k.c.text_base)
        .wrap_anywhere()
}

fn detail(label: impl Into<String>, k: &Kit) -> El {
    text(label.into())
        .font(k.ty.text_xsmall)
        .color(k.c.text_muted)
        .wrap_anywhere()
}

fn prose(value: &str, k: &Kit) -> El {
    text(value.to_owned())
        .font(k.ty.ui)
        .color(k.c.text_base)
        .wrap_anywhere()
        .selectable(true)
        .w_full()
}

fn rule(k: &Kit) -> El {
    el().w_full().h(1.0).fill(k.c.border_base)
}

/// What a scrolling view or the composer holds, at a readable width.
fn column(body: El) -> El {
    col()
        .w_full()
        .items_center()
        .child(col().w_full().max_w(COLUMN).px(20.).child(body.w_full()))
}

/// Which of the chat's views shows. Follow-ups carries the count that needs
/// the person, in the one colour kept for that.
fn tab(p: &Panel, view: View, key: &'static str, label: &'static str, k: &Kit) -> El {
    let on = p.view == view;
    let n = if view == View::FollowUps {
        p.count()
    } else {
        0
    };
    let name = if n > 0 {
        format!("{label}, needs you: {n}")
    } else {
        label.to_owned()
    };
    let (font, ink) = if on {
        (k.ty.ui_medium, k.c.text_base)
    } else {
        (k.ty.ui, k.c.text_muted)
    };
    let mut tab = k
        .interactive(row().key(key))
        .role("tab")
        .label(name)
        .checked(on)
        .h(28.)
        .px(8.)
        .gap(6.)
        .center_y()
        .radius(6.)
        .shrink_by(0.)
        .child(text(label).font(font).color(ink));
    if on {
        tab = tab.fill(k.c.layer_03);
    }
    if n > 0 {
        tab = tab.child(
            text(n.to_string())
                .font(k.ty.ui_medium)
                .color(k.c.warning.fg),
        );
    }
    tab.on_press(move |s: &mut State| s.guillam.view = view)
}

pub(super) fn view(s: &State, k: &Kit, layer: &mut Vec<El>) -> El {
    let p = &s.guillam;
    if let Some(confirm) = &p.confirm {
        confirmation(confirm, k, layer);
    }
    let status = match p.work {
        Some(Work::Refresh) if p.data.is_none() => "Loading…",
        Some(Work::Undo) => "Undoing…",
        Some(Work::Decide | Work::Done | Work::Memory | Work::Weekly | Work::Card) => "Saving…",
        // A request's progress shows under it.
        _ => "",
    };
    let top = row()
        .w_full()
        .h(44.)
        .px(12.)
        .gap(2.)
        .center_y()
        .child(
            row()
                .role("tablist")
                .label("Guillam")
                .gap(2.)
                .center_y()
                .child(tab(p, View::Chat, "chat-tab", "Chat", k))
                .child(tab(p, View::FollowUps, "followups-tab", "Follow-ups", k))
                .child(tab(p, View::Memory, "memory-tab", "Memory & brief", k)),
        )
        .child(el().grow(1.))
        .child(
            text(status)
                .key("personal-status")
                .font(k.ty.text_xsmall)
                .color(k.c.text_muted)
                .live_region(LiveRegion::Polite)
                .truncate()
                .shrink()
                .min_w(0.),
        );
    let (key, spec, body) = match (&p.data, p.view) {
        (None, _) => ("chat-loading", ScrollSpec::default(), col()),
        (Some(d), View::Chat) => ("chat-scroll", ScrollSpec::stick_bottom(), chat(s, d, k)),
        (Some(d), View::FollowUps) => (
            "followups-scroll",
            ScrollSpec::default(),
            match &p.review {
                Some(review) => editor(p, review, d, k),
                None => followups(s, d, k),
            },
        ),
        (Some(d), View::Memory) => ("memory-scroll", ScrollSpec::default(), settings(p, d, k)),
    };
    let mut pane = col()
        .key("chat")
        .role("region")
        .label("Guillam, your private chat")
        .w_full()
        .h_full()
        .min_h(0.)
        .child(top)
        .child(rule(k))
        .child(
            col()
                .key(key)
                .w_full()
                .grow(1.)
                .min_h(0.)
                .scroll(spec)
                .child(column(body).pt(16.).pb(20.)),
        );
    if let Some(error) = &p.error {
        let mut line = row().gap(8.).center_y().child(
            detail(error.clone(), k)
                .key("personal-error")
                .role("alert")
                .color(k.c.danger.fg)
                .grow(1.)
                .min_w(0.),
        );
        // A request that didn't send has its own way to go again.
        if !p.out {
            line = line.child(
                button("Refresh")
                    .disabled(p.writing())
                    .on_press(State::refresh_guillam)
                    .build(k)
                    .key("personal-refresh"),
            );
        }
        pane = pane.child(column(line).pb(8.));
    }
    if p.view == View::Chat {
        pane = pane.child(column(composer(p, k)).pb(16.));
    }
    pane
}

fn composer(p: &Panel, k: &Kit) -> El {
    let long = p.ask.text.trim().encode_utf16().count() > 4000;
    let field = TextArea::new(&p.ask)
        .label("Ask Guillam in your personal Space")
        .placeholder("Ask about your notes or add a to-do…")
        .plain()
        .width(None)
        .auto_grow(1, 10)
        .on_edit(|s: &mut State| &mut s.guillam.ask)
        .on_submit(State::send_ask)
        .build(k)
        .key("ask")
        .w_full();
    let mut actions = row().w_full().gap(6.).center_y();
    if long {
        actions = actions.child(detail("Limit: 4,000 characters", k).color(k.c.danger.fg));
    } else if p.ask.text.is_empty() {
        actions = actions.child(
            button("Plan a follow-up")
                .icon(&glyphs::CLOCK)
                .on_press(|s: &mut State, tx: &mut Tx| s.start_ask("Follow up on ", tx))
                .build(k)
                .key("ask-follow-up"),
        );
    } else {
        actions = actions.child(detail("Return to send", k).px(8.));
    }
    let send = button("Send")
        .variant(ButtonVariant::Contrast)
        .disabled(p.writing() || p.out || p.data.is_none() || p.ask.text.trim().is_empty() || long)
        .on_press(State::send_ask)
        .build(k)
        .key("ask-send");
    col()
        .w_full()
        .padding(6.)
        .gap(2.)
        .radius(12.)
        .fill(k.c.bg_base)
        .border(1., k.c.border_strong)
        .child(field)
        .child(actions.child(el().grow(1.)).child(send))
}

/// The conversation, oldest first. What an answer changed or proposed sits
/// under it, to open, undo or approve there.
fn chat(s: &State, d: &Personal, k: &Kit) -> El {
    let p = &s.guillam;
    let mut list = col().w_full().gap(20.);
    if d.turns.is_empty() && !p.out {
        return welcome(s, k);
    }
    let shown = if p.history { d.turns.len() } else { RECENT };
    if d.turns.len() > shown {
        list = list.child(
            row().w_full().justify_center().child(
                button("Earlier messages")
                    .on_press(|s: &mut State| s.guillam.history = true)
                    .build(k)
                    .key("personal-history"),
            ),
        );
    }
    let year = crate::this_year();
    let mut day = String::new();
    for request in d.turns.iter().take(shown).rev() {
        // One just sent has no date until the server's copy arrives.
        let date = if request.at.is_empty() {
            String::new()
        } else {
            crate::sydney_date(&request.at, year)
        };
        if !date.is_empty() && date != day {
            list = list.child(
                row()
                    .w_full()
                    .justify_center()
                    .child(detail(date.clone(), k)),
            );
            day = date;
        }
        list = list.child(turn(s, d, request, k));
    }
    if let Some((id, question)) = p.sent.as_ref().filter(|_| p.out) {
        let mut item = col()
            .key(format!("turn/{id}"))
            .w_full()
            .gap(8.)
            .child(bubble(question, k));
        if p.work == Some(Work::Ask) {
            item = item.child(detail("Working…", k));
        } else {
            item = item.child(
                row()
                    .w_full()
                    .justify_end()
                    .center_y()
                    .gap(4.)
                    .child(detail("Not sent", k).live_region(LiveRegion::Polite))
                    .child(
                        button("Edit")
                            .disabled(p.writing())
                            .on_press(State::recall_ask)
                            .build(k)
                            .key("ask-recall"),
                    )
                    .child(
                        button("Try again")
                            .variant(ButtonVariant::Neutral)
                            .disabled(p.writing())
                            .on_press(State::post_ask)
                            .build(k)
                            .key("ask-again"),
                    ),
            );
        }
        list = list.child(item);
    }
    list
}

/// An empty conversation: what it's for, and ways to begin that leave the
/// words in the composer to finish.
fn welcome(s: &State, k: &Kit) -> El {
    let mut starters = vec![
        (
            "What’s still to do?".to_owned(),
            "What’s still to do?".to_owned(),
        ),
        ("Add a to-do".to_owned(), "Add a to-do: ".to_owned()),
    ];
    // Guillam reads the personal Space only.
    if let (Some(Load::Ready(page)), Some(space)) = (&s.page, s.personal_space())
        && s.shown(space, &page.id)
    {
        let ask = format!("Summarise “{}”", page.title);
        starters.insert(0, (ask.clone(), ask));
    }
    let mut row_ = row().w_full().gap(6.).flex_wrap();
    // Not over something being written.
    if s.guillam.ask.text.trim().is_empty() {
        for (i, (label, words)) in starters.into_iter().enumerate() {
            let name = label.clone();
            row_ = row_.child(
                button(&label)
                    .variant(ButtonVariant::Neutral)
                    .label_with(move |font, ink| {
                        text(name).font(font).color(ink).truncate().shrink()
                    })
                    .on_press(move |s: &mut State, tx: &mut Tx| s.start_ask(&words, tx))
                    .build(k)
                    .key(format!("starter/{i}"))
                    .min_w(0.)
                    .shrink(),
            );
        }
    }
    col()
        .key("chat-empty")
        .w_full()
        .gap(12.)
        .pt(24.)
        .child(
            text("Ask about your pages, add to-dos or plan a follow-up.")
                .font(k.ty.body)
                .color(k.c.text_muted)
                .wrap(),
        )
        .child(row_)
}

fn bubble(words: &str, k: &Kit) -> El {
    row().w_full().justify_end().pl(40.).child(
        text(words.to_owned())
            .font(k.ty.body)
            .color(k.c.text_base)
            .wrap_anywhere()
            .selectable(true)
            .shrink()
            .min_w(0.)
            .max_w(520.)
            .px(12.)
            .py(8.)
            .radius(12.)
            .fill(k.c.layer_03),
    )
}

fn source(key: String, page: &str, title: &str, k: &Kit) -> El {
    let id = page.to_owned();
    let name = title.to_owned();
    button(&format!("Open {title}"))
        .icon(&glyphs::FILE_TEXT)
        .label_with(move |font, ink| text(name).font(font).color(ink).truncate().shrink())
        .on_press(move |s: &mut State| s.personal_source(&id))
        .build(k)
        .key(key)
        .min_w(0.)
        .shrink()
}

/// One request and its answer.
fn turn(s: &State, d: &Personal, request: &Request, k: &Kit) -> El {
    let p = &s.guillam;
    let id = &request.id;
    let t = &request.turn;
    let mut item = col()
        .key(format!("turn/{id}"))
        .w_full()
        .gap(10.)
        .child(bubble(&request.text, k));
    if let Some(answer) = t.answer.as_ref().filter(|a| !a.is_empty()) {
        item = item.child(Markdown::new(answer.clone()).selectable(true).build(k));
    }
    match t.status.as_str() {
        "running" => {
            item = item.child(detail("Working…", k).live_region(LiveRegion::Polite));
        }
        "failed" => {
            item = item.child(detail("Request failed", k).live_region(LiveRegion::Polite));
        }
        _ => {}
    }
    if !t.changes.is_empty() {
        item = item.child(changes(p, request, k));
    }
    // A page that changed is linked beside what changed on it.
    let read = t.sources.iter().filter(|page| {
        !t.changes
            .iter()
            .any(|c| c.page.id == page.id && c.state != "undone")
    });
    let mut pages = row().w_full().center_y().flex_wrap().gap(4.);
    let mut any = false;
    for page in read {
        any = true;
        pages = pages.child(source(
            format!("source/{id}/{}", page.id),
            &page.id,
            &page.title,
            k,
        ));
    }
    if any {
        item = item.child(pages);
    }
    for f in d
        .followups
        .iter()
        .filter(|f| f.turn.as_deref() == Some(id.as_str()))
    {
        item = item.child(followup(s, f, k));
    }
    for c in d
        .cards
        .iter()
        .filter(|c| c.turn == *id && c.state != "saved")
    {
        item = item.child(work_card(s, c, k));
    }
    item
}

/// What a request changed, with the one Undo that takes it all back.
fn changes(p: &Panel, request: &Request, k: &Kit) -> El {
    let id = &request.id;
    let t = &request.turn;
    let mut card = col()
        .w_full()
        .gap(8.)
        .padding(12.)
        .radius(8.)
        .border(1., k.c.border_base);
    for (i, change) in t.changes.iter().enumerate() {
        let action = match (&*change.state, &*change.kind) {
            ("undone", _) => "Undone",
            ("kept", _) => "Changed since, not undone",
            (_, "tick") => "Ticked",
            (_, "untick") => "Unticked",
            (_, "notes") => "Added notes",
            (_, "page") => "Created page",
            _ => "Added",
        };
        let mut line = row().w_full().gap(8.).center_y().child(
            col()
                .grow(1.)
                .min_w(0.)
                .gap(2.)
                .child(prose(&change.text, k))
                .child(detail(action, k)),
        );
        if change.state != "undone" {
            line = line.child(row().max_w(180.).child(source(
                format!("change/{id}/{i}"),
                &change.page.id,
                &change.page.title,
                k,
            )));
        }
        card = card.child(line);
    }
    if t.status != "running" && t.changes.iter().any(|c| c.state == "made") {
        let turn = id.clone();
        card = card.child(
            row().w_full().child(
                button("Undo")
                    .variant(ButtonVariant::Neutral)
                    .disabled(p.writing())
                    .on_press(move |s: &mut State| s.undo_turn(turn.clone()))
                    .build(k)
                    .key(format!("undo/{id}")),
            ),
        );
    }
    card
}

/// Every follow-up, suggestion and page review, however old the request that
/// made it: those that need the person, those under way or to come, and the
/// finished follow-ups on request.
fn followups(s: &State, d: &Personal, k: &Kit) -> El {
    let p = &s.guillam;
    let n = p.count();
    let mut body = col().w_full().gap(20.);
    if n > 0 {
        let mut needs = col().w_full().gap(10.).child(
            heading(format!("Needs you · {n}"), k)
                .color(k.c.warning.fg)
                .live_region(LiveRegion::Polite),
        );
        for f in d.followups.iter().filter(|f| needs_you(f)) {
            needs = needs.child(followup(s, f, k));
        }
        for c in d.cards.iter().filter(|c| card_needs_you(c)) {
            needs = needs.child(work_card(s, c, k));
        }
        body = body.child(needs);
    }
    let scheduled: Vec<_> = d
        .followups
        .iter()
        .filter(|f| f.state == "scheduled")
        .collect();
    let reviews: Vec<_> = d
        .cards
        .iter()
        .filter(|c| matches!(c.state.as_str(), "queued" | "running"))
        .collect();
    if n == 0 && scheduled.is_empty() && reviews.is_empty() {
        body = body.child(
            col()
                .w_full()
                .gap(12.)
                .items_start()
                .child(
                    text("Nothing needs you, and nothing is scheduled.")
                        .font(k.ty.body)
                        .color(k.c.text_muted)
                        .wrap(),
                )
                .child(
                    button("Plan a follow-up")
                        .variant(ButtonVariant::Neutral)
                        .on_press(|s: &mut State, tx: &mut Tx| {
                            if s.guillam.ask.text.trim().is_empty() {
                                s.start_ask("Follow up on ", tx);
                            } else {
                                // Something's being written there already.
                                s.guillam.view = View::Chat;
                                tx.focus("ask", false);
                            }
                        })
                        .build(k)
                        .key("plan-follow-up"),
                ),
        );
    }
    if !reviews.is_empty() {
        let mut list = col().w_full().gap(10.).child(heading("Page reviews", k));
        for c in reviews {
            list = list.child(work_card(s, c, k));
        }
        body = body.child(list);
    }
    if !scheduled.is_empty() {
        let mut list = col().w_full().gap(10.).child(heading("Scheduled", k));
        for f in scheduled {
            list = list.child(followup(s, f, k));
        }
        body = body.child(list);
    }
    let closed: Vec<_> = d
        .followups
        .iter()
        .filter(|f| matches!(f.state.as_str(), "done" | "cancelled"))
        .collect();
    if !closed.is_empty() {
        body = body.child(
            row().child(
                button(if p.finished {
                    "Hide finished"
                } else {
                    "Show finished"
                })
                .expanded(p.finished)
                .on_press(|s: &mut State| s.guillam.finished = !s.guillam.finished)
                .build(k)
                .key("followups-finished"),
            ),
        );
    }
    if p.finished {
        for f in closed {
            body = body.child(followup(s, f, k));
        }
    }
    body
}

/// A memory suggestion, shown word for word, or a page review and its result.
fn work_card(s: &State, c: &Card, k: &Kit) -> El {
    let p = &s.guillam;
    let id = &c.id;
    let memory = c.kind == "memory";
    let mut card = col()
        .key(format!("card/{id}"))
        .w_full()
        .gap(6.)
        .padding(12.)
        .radius(8.)
        .fill(k.c.bg_base)
        .border(1., k.c.border_base)
        .child(if memory {
            prose(&c.text, k)
        } else {
            heading(c.text.clone(), k).selectable(true)
        })
        .child(
            detail(card_status(c), k)
                .color(if card_needs_you(c) {
                    k.c.warning.fg
                } else {
                    k.c.text_muted
                })
                .live_region(LiveRegion::Polite),
        );
    if let Some(result) = c.result.as_ref().filter(|r| !r.is_empty()) {
        card = card.child(if c.state == "ready" {
            Markdown::new(result.clone()).selectable(true).build(k)
        } else {
            prose(result, k)
        });
    }
    for page in c.source.iter().chain(&c.additional) {
        card = card.child(row().w_full().child(source(
            format!("card-source/{id}/{}", page.id),
            &page.id,
            &page.title,
            k,
        )));
    }
    let mut actions = row().w_full().center_y().gap(4.).flex_wrap();
    if c.state == "proposed" {
        // Adding to memory would leave words being typed there out of date.
        let editing = memory && p.memory_unsaved();
        if editing {
            card = card.child(detail(MEMORY_EDITS, k));
            actions = actions.child(
                button("Continue editing")
                    .variant(ButtonVariant::Neutral)
                    .on_press(|s: &mut State, tx: &mut Tx| {
                        s.guillam.view = View::Memory;
                        tx.focus("memory", false);
                    })
                    .build(k)
                    .key(format!("card-memory/{id}")),
            );
        } else {
            let answering = memory
                && p.data
                    .iter()
                    .flat_map(|d| &d.turns)
                    .any(|r| r.turn.status == "running");
            if !memory {
                card = card.child(detail(review_scope(c), k));
            } else if answering {
                card = card.child(detail(STILL_ANSWERING, k));
            }
            let accept = c.clone();
            actions = actions.child(
                button(card_accept(c))
                    .variant(ButtonVariant::Neutral)
                    .disabled(p.writing() || answering || (!memory && c.source.is_none()))
                    .on_press(move |s: &mut State| s.decide_card(accept.clone(), "accept"))
                    .build(k)
                    .key(format!("accept/{id}")),
            );
        }
    }
    let dismiss = c.clone();
    card.child(
        actions.child(el().grow(1.)).child(
            button(card_dismiss(c))
                .disabled(p.writing())
                .on_press(move |s: &mut State| {
                    if dismiss.state == "ready" {
                        s.guillam.confirm = Some(Confirm::Dismiss(Box::new(dismiss.clone())));
                    } else {
                        s.decide_card(dismiss.clone(), "dismiss");
                    }
                })
                .build(k)
                .key(format!("dismiss/{id}")),
        ),
    )
}

/// Where what's in memory came from, for what was suggested in the chat.
fn provenance(d: &Personal, k: &Kit) -> Option<El> {
    let mut list = col().w_full().gap(10.).child(heading("Saved from chat", k));
    let mut any = false;
    for c in d.cards.iter().filter(|c| card_remembered(c, &d.memory)) {
        any = true;
        let from = d.turns.iter().find(|r| r.id == c.turn).map_or_else(
            || "From an earlier chat".to_owned(),
            |r| format!("From “{}”", gist(&r.text)),
        );
        let mut line = row().w_full().gap(8.).center_y().child(
            col()
                .grow(1.)
                .min_w(0.)
                .gap(2.)
                .child(prose(&c.text, k))
                .child(detail(from, k)),
        );
        if let Some(page) = &c.source {
            line = line.child(row().max_w(180.).child(source(
                format!("memory-source/{}", c.id),
                &page.id,
                &page.title,
                k,
            )));
        }
        list = list.child(line.key(format!("remembered/{}", c.id)));
    }
    any.then_some(list)
}

fn followup(s: &State, f: &FollowUp, k: &Kit) -> El {
    let p = &s.guillam;
    let busy = p.writing();
    // Edits open on this one, or on another, which Edit mustn't replace.
    let editing = p.review.as_ref().map(|r| r.item.id == f.id);
    let id = &f.id;
    let state = match f.state.as_str() {
        "proposed" => "Proposed",
        "changed" => "Source changed",
        "due" if f.late => "Due · late",
        "due" => "Due",
        "done" => "Done",
        "cancelled" => "Cancelled",
        _ => "Scheduled",
    };
    let due = crate::followup_time(&f.due);
    let mut card = col()
        .key(format!("follow/{id}"))
        .w_full()
        .gap(6.)
        .padding(12.)
        .radius(8.)
        .fill(k.c.bg_base)
        .border(1., k.c.border_base)
        .child(heading(f.title.clone(), k))
        .child(
            row()
                .w_full()
                .gap(4.)
                .child(
                    detail(state, k)
                        .color(if needs_you(f) {
                            k.c.warning.fg
                        } else {
                            k.c.text_muted
                        })
                        .shrink_by(0.),
                )
                .child(detail(format!("· {due}"), k).grow(1.).min_w(0.)),
        );
    if !f.draft.is_empty() {
        card = card.child(prose(&f.draft, k));
    }
    let pages = s.personal_space().and_then(|sp| s.pages.get(sp));
    let title = match pages {
        Some(Load::Ready(pages)) => pages
            .iter()
            .find(|page| page.id == f.page)
            .map(|page| page.title.as_str()),
        _ => None,
    };
    let mut links = row().w_full().gap(4.).flex_wrap().child(source(
        format!("follow-page/{id}"),
        &f.page,
        title.unwrap_or("To-do page"),
        k,
    ));
    if let Some(page) = f.source.as_ref().filter(|page| **page != f.page) {
        links = links.child(source(
            format!("follow-source/{id}"),
            page,
            "Draft source",
            k,
        ));
    }
    card = card.child(links);
    if matches!(&*f.state, "done" | "cancelled") {
        return card;
    }
    if editing == Some(true) {
        let item = f.clone();
        return card.child(
            row().child(
                button("Continue editing")
                    .variant(ButtonVariant::Neutral)
                    .on_press(move |s: &mut State| s.guillam.edit(item.clone()))
                    .build(k)
                    .key(format!("edit/{id}")),
            ),
        );
    }
    let (label, action) = match &*f.state {
        "proposed" | "changed" => ("Save", "save"),
        _ => ("Mark done", "done"),
    };
    if f.state == "changed" {
        card = card.child(detail("Check the source before saving again.", k));
    } else if f.state == "proposed" {
        card = card.child(detail("Save to schedule this follow-up.", k));
    }
    let (act, edit, cancel) = (f.clone(), f.clone(), f.clone());
    card.child(
        row()
            .w_full()
            .center_y()
            .gap(4.)
            .flex_wrap()
            .child(
                button(label)
                    .variant(ButtonVariant::Neutral)
                    .disabled(busy)
                    .on_press(move |s: &mut State| s.decide(act.clone(), action))
                    .build(k)
                    .key(format!("{action}/{id}")),
            )
            .child(
                button("Edit")
                    .disabled(busy || editing.is_some())
                    .on_press(move |s: &mut State, tx: &mut Tx| {
                        s.guillam.edit(edit.clone());
                        tx.focus("follow-due", false);
                    })
                    .build(k)
                    .key(format!("edit/{id}")),
            )
            .child(el().grow(1.))
            .child(
                button("Cancel")
                    .disabled(busy)
                    .on_press(move |s: &mut State| {
                        s.guillam.confirm = Some(Confirm::Cancel(Box::new(cancel.clone())))
                    })
                    .build(k)
                    .key(format!("cancel/{id}")),
            ),
    )
}

fn editor(p: &Panel, review: &Review, data: &Personal, k: &Kit) -> El {
    let stale = !data
        .followups
        .iter()
        .any(|f| f.id == review.item.id && f.revision == review.item.revision);
    let due = TextInput::new(&review.due)
        .label("Date and time in Sydney")
        .placeholder("YYYY-MM-DD HH:mm")
        .read_only(p.writing())
        .on_edit(|s: &mut State| match &mut s.guillam.review {
            Some(r) => &mut r.due,
            None => &mut s.scratch,
        })
        .build(k)
        .key("follow-due")
        .w_full();
    let draft = TextArea::new(&review.draft)
        .label("Draft")
        .placeholder("Optional draft")
        .return_inserts_newline(true)
        .width(None)
        .auto_grow(4, 12)
        .read_only(p.writing())
        .on_edit(|s: &mut State| match &mut s.guillam.review {
            Some(r) => &mut r.draft,
            None => &mut s.scratch,
        })
        .build(k)
        .key("follow-draft")
        .w_full();
    let mut body = col()
        .w_full()
        .gap(8.)
        .child(detail("Edit follow-up", k))
        .child(heading(review.item.title.clone(), k))
        .child(detail("Sydney time · YYYY-MM-DD HH:mm", k))
        .child(due)
        .child(detail("Draft", k).pt(6.))
        .child(draft);
    let long = review.draft.text.encode_utf16().count() > 4000;
    if stale {
        body = body.child(detail("This follow-up changed elsewhere. Copy your edits, then discard to see the latest version.", k).role("alert"));
    } else if long {
        body = body.child(detail("Limit: 4,000 characters", k).role("alert"));
    }
    let save = button("Save")
        .variant(ButtonVariant::Contrast)
        .disabled(p.writing() || stale || long || review.due.text.trim().is_empty())
        .on_press(|s: &mut State| {
            if let Some(r) = &s.guillam.review {
                let mut item = r.item.clone();
                item.due = r.due.text.trim().to_owned();
                item.draft = r.draft.text.clone();
                s.decide(item, "save");
            }
        })
        .build(k)
        .key("follow-save");
    body.child(
        row().gap(6.).child(save).child(
            button("Discard edits")
                .disabled(p.writing())
                .on_press(|s: &mut State| s.guillam.close_review())
                .build(k)
                .key("follow-discard"),
        ),
    )
}

fn settings(p: &Panel, d: &Personal, k: &Kit) -> El {
    let mut body = col().w_full().gap(10.).child(heading("Private memory", k));
    let revision = d.revision;
    if let Some((base, edit)) = &p.memory {
        let count = edit.text.encode_utf16().count();
        let stale = *base != revision;
        let field = TextArea::new(edit)
            .label("Private memory")
            .placeholder("What should Guillam remember?")
            .return_inserts_newline(true)
            .width(None)
            .auto_grow(4, 12)
            .read_only(p.writing())
            .on_edit(|s: &mut State| match &mut s.guillam.memory {
                Some((_, edit)) => edit,
                None => &mut s.scratch,
            })
            .build(k)
            .key("memory")
            .w_full();
        body = body
            .child(field)
            .child(detail(format!("{count} / 4,000 characters"), k));
        if stale {
            body = body.child(detail("Memory changed elsewhere. Copy your edits, then discard to review the latest version.", k).role("alert"));
        }
        body = body.child(
            row()
                .gap(6.)
                .child(
                    button("Save")
                        .variant(ButtonVariant::Contrast)
                        .disabled(p.writing() || stale || count > 4000 || edit.text == d.memory)
                        .on_press(move |s: &mut State| {
                            if let Some((_, edit)) = &s.guillam.memory {
                                if edit.text.trim().is_empty() {
                                    s.guillam.confirm = Some(Confirm::Forget(revision));
                                } else {
                                    s.save_memory(revision, edit.text.clone());
                                }
                            }
                        })
                        .build(k)
                        .key("memory-save"),
                )
                .child(
                    button("Discard edits")
                        .disabled(p.writing())
                        .on_press(|s: &mut State| s.guillam.memory = None)
                        .build(k)
                        .key("memory-discard"),
                ),
        );
    } else {
        body = body.child(if d.memory.is_empty() {
            detail("Nothing saved yet.", k)
        } else {
            prose(&d.memory, k)
        });
        let label = if d.memory.is_empty() {
            "Add memory"
        } else {
            "Edit"
        };
        let mut actions = row().gap(6.).child(
            button(label)
                .variant(ButtonVariant::Neutral)
                .disabled(p.writing())
                .on_press(|s: &mut State, tx: &mut Tx| {
                    if let Some(d) = &s.guillam.data {
                        s.guillam.memory = Some((d.revision, TextEdit::new(d.memory.clone())));
                        tx.focus("memory", false);
                    }
                })
                .build(k)
                .key("memory-edit"),
        );
        if !d.memory.is_empty() {
            actions = actions.child(
                button("Remove")
                    .disabled(p.writing())
                    .on_press(move |s: &mut State| {
                        s.guillam.confirm = Some(Confirm::Forget(revision))
                    })
                    .build(k)
                    .key("memory-remove"),
            );
        }
        body = body.child(actions);
    }
    if let Some(saved) = provenance(d, k) {
        body = body.child(rule(k)).child(saved);
    }
    let weekly = Switch::new(d.weekly)
        .label("Weekly brief")
        .hide_label()
        .key("weekly")
        .track_on_color(k.c.text_base)
        .disabled(p.writing())
        .on_toggle(|s: &mut State| {
            if let Some(data) = &s.guillam.data {
                let enable = !data.weekly;
                s.personal_call(Work::Weekly, move |api| {
                    api.weekly(enable).map(Reply::Snapshot)
                });
            }
        })
        .build(k);
    body = body
        .child(rule(k))
        .child(
            row()
                .w_full()
                .center_y()
                .child(heading("Weekly brief", k))
                .child(el().grow(1.))
                .child(weekly),
        )
        .child(detail(
            "Get a brief now and every Monday at 9am Sydney time.",
            k,
        ));
    if let Some(brief) = &d.brief {
        body = body.child(prose(brief, k));
    }
    body
}

fn confirmation(action: &Confirm, k: &Kit, layer: &mut Vec<El>) {
    let (title, message, label) = match action {
        Confirm::Cancel(f) => (
            "Cancel follow-up?",
            format!("“{}” stays on your to-do list.", f.title),
            "Cancel follow-up",
        ),
        Confirm::Dismiss(_) => (
            "Dismiss review?",
            "This removes the result from all your devices. The page stays as it is.".into(),
            "Dismiss",
        ),
        Confirm::Forget(_) => (
            "Remove private memory?",
            "This removes all of Guillam’s saved memory on every device.".into(),
            "Remove",
        ),
    };
    let keep = |s: &mut State| s.guillam.confirm = None;
    let controls = row()
        .gap(8.)
        .justify_end()
        .child(
            Button::new("Keep")
                .on_press(keep)
                .build(k)
                .key("personal-keep"),
        )
        .child(
            Button::new(label)
                .variant(ButtonVariant::Danger)
                .on_press(|s: &mut State| match s.guillam.confirm.take() {
                    Some(Confirm::Cancel(item)) => s.decide(*item, "cancel"),
                    Some(Confirm::Dismiss(card)) => s.decide_card(*card, "dismiss"),
                    Some(Confirm::Forget(revision)) => s.save_memory(revision, String::new()),
                    None => (),
                })
                .build(k)
                .key("personal-confirm"),
        );
    Dialog::new("personal-confirmation", title)
        .width(390.)
        .fit()
        .open(true)
        .on_close(keep)
        .child(prose(&message, k))
        .footer(controls)
        .build(k, layer);
}

/// A fictional trip, with the source page open beside the proposal.
pub(super) fn sample(s: &mut State, empty: bool) {
    crate::sample(s);
    let title = "Harbour walk";
    let id = "pg_3k9x2m7q";
    let task = "Confirm the ferry with Sam";
    if let Some(Load::Ready(pages)) = s.pages.get_mut("sp_personal") {
        pages[0].title = title.into();
        pages[0].path = "harbour-walk".into();
        pages[1].title = "Packing list".into();
        pages[1].path = "harbour-walk/packing-list".into();
    }
    if let Some(Load::Ready(page)) = &mut s.page {
        page.title = title.into();
        page.path = "harbour-walk".into();
        page.tags = vec!["trips".into()];
        page.format = "rich".into();
        page.blocks = serde_json::from_value(serde_json::json!([
            {"id":"7f3a","rev":1,"type":"heading","level":1,"text":title},
            {"id":"09c1","rev":1,"type":"paragraph","text":"Meet at Circular Quay by 9:45 for the 10am ferry to Manly. Sam will bring the maps."},
            {"id":"0a1b","rev":1,"type":"heading","level":2,"text":"The walk"},
            {"id":"b2e4","rev":1,"type":"paragraph","text":"Follow the coast to Shelly Beach. Stop for lunch under the trees before the walk back."},
            {"id":"b2e5","rev":1,"type":"heading","level":2,"text":"Before Thursday"},
            {"id":"f6a0","rev":1,"type":"todo","text":"Plan the crossings"},
            {"id":"f6a1","rev":1,"type":"todo","level":1,"checked":true,"text":"Check the timetable"},
            {"id":"f6a2","rev":1,"type":"todo","level":1,"text":task,"notes":{"text":"Meet at Wharf 3, Circular Quay."}}
        ])).unwrap();
    }
    s.segments.clear();
    s.rebuild();
    s.desk.both = true;
    let mut d = Personal::default();
    if !empty {
        let page = api::PageRef {
            id: id.into(),
            title: title.into(),
        };
        d.followups.push(FollowUp {
            id: "ferry".into(),
            page: id.into(),
            todo: "f6a2".into(),
            title: task.into(),
            due: "2027-01-07 09:00".into(),
            draft: "Hi Sam, can we meet at Circular Quay at 9:45 for the 10am ferry?".into(),
            state: "proposed".into(),
            revision: 1,
            turn: Some("trip".into()),
            ..Default::default()
        });
        d.turns.push(Request {
            id: "trip".into(),
            at: "2027-01-05T23:00:00Z".into(),
            text: "Add a to-do to confirm the ferry. Draft a message for Thursday at 9am.".into(),
            turn: Turn {
                status: "done".into(),
                answer: Some("The draft is ready for review.".into()),
                sources: vec![page.clone()],
                changes: vec![api::Change {
                    kind: "todo".into(),
                    text: task.into(),
                    page,
                    state: "made".into(),
                }],
            },
        });
        // The server's order: newest first.
        d.turns.push(Request {
            id: "pack".into(),
            at: "2027-01-03T22:10:00Z".into(),
            text: "What did I say to bring?".into(),
            turn: Turn {
                status: "done".into(),
                answer: Some(
                    "Your packing list has:\n\n- Sunscreen and a hat\n- Two litres of water each\n- Lunch for Shelly Beach".into(),
                ),
                sources: vec![api::PageRef {
                    id: "pg_a1b2c3d4".into(),
                    title: "Packing list".into(),
                }],
                changes: vec![],
            },
        });
        d.memory = "I prefer morning walks and travel by ferry when possible.".into();
        d.weekly = true;
        d.brief = Some(format!(
            "4 Jan · 2 open\n{title}: Plan the crossings\n{title}: {task}"
        ));
    }
    s.guillam.data = Some(d);
}

/// A suggestion or review in each state. Only the first three were made by
/// requests still in the sample's chat.
fn sample_cards(d: &mut Personal) {
    let walk = ("pg_3k9x2m7q", "Harbour walk");
    let packing = ("pg_a1b2c3d4", "Packing list");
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
    d.memory.push_str("\n\nI pack lunch rather than buying it.");
    d.turns[0]
        .text
        .push_str(" Remember who will bring the maps. Check my packing list against the walk plan weekly for three weeks from Monday at 9am.");
    d.turns[1].text.push_str(
        " Remember my lunch preference from the packing list and check it for a hot day.",
    );
    d.cards = vec![
        card("sam-maps", "memory", "proposed", "Sam will bring the maps.", "trip", walk),
        Card {
            due: Some("2027-01-04 09:00".into()),
            weeks: Some(3),
            additional: vec![api::PageRef { id: packing.0.into(), title: packing.1.into() }],
            ..card("last-ferry", "review", "proposed", "What’s missing from the packing list for the walk?", "trip", walk)
        },
        card("hot-day", "review", "running", "Is anything missing from the packing list for a hot day?", "pack", packing),
        Card {
            due: Some("2027-01-07 07:00".into()),
            weeks: Some(2),
            ..card("day-before", "review", "queued", "What’s still open the morning we leave?", "earlier", walk)
        },
        Card {
            result: Some("You’ve picked the “10am ferry to Manly”. Two decisions remain:\n\n- Which ferry will you take back?\n- When will you stop for lunch?".into()),
            ..card("gaps", "review", "ready", "What’s missing from the walk plan?", "earlier", walk)
        },
        Card {
            result: Some("The page changed or is unavailable. Ask for a fresh review.".into()),
            ..card("water", "review", "changed", "Is there enough water on the list for two?", "earlier", packing)
        },
        Card {
            result: Some("Guillam couldn’t finish the review. Ask again to retry.".into()),
            ..card("timing", "review", "failed", "How long is the walk to Shelly Beach?", "earlier", walk)
        },
        card("lunch", "memory", "saved", "I pack lunch rather than buying it.", "pack", packing),
    ];
}

/// The sample with its follow-ups and cards, one of each kind, and no page
/// beside them.
pub(super) fn sample_followups(s: &mut State) {
    sample(s, false);
    s.show_chat_alone();
    s.guillam.view = View::FollowUps;
    let d = s.guillam.data.as_mut().expect("the sample");
    for (id, title, due, state) in [
        ("maps", "Print the coast maps", "2027-01-06 08:00", "due"),
        ("hats", "Buy sunscreen", "2027-01-06 17:30", "scheduled"),
    ] {
        d.followups.push(FollowUp {
            id: id.into(),
            title: title.into(),
            due: due.into(),
            state: state.into(),
            turn: None,
            draft: String::new(),
            ..d.followups[0].clone()
        });
    }
    sample_cards(d);
}

pub(super) fn sample_memory(s: &mut State) {
    sample(s, false);
    sample_cards(s.guillam.data.as_mut().expect("the sample"));
    s.guillam.view = View::Memory;
}

/// A request that couldn't reach the server, still in the conversation, after
/// answers with cards under them.
pub(super) fn sample_unsent(s: &mut State) {
    sample(s, false);
    sample_cards(s.guillam.data.as_mut().expect("the sample"));
    s.guillam.sent = Some(("later".into(), "Is the ferry on time today?".into()));
    s.guillam.out = true;
    s.guillam.error = Some("Couldn't reach Guillam. Check your connection and try again.".into());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_keeps_the_revisions_and_edits_the_person_is_reviewing() {
        let mut s = crate::init();
        sample(&mut s, false);
        let mut latest = s.guillam.data.clone().unwrap();
        s.guillam.edit(latest.followups[0].clone());
        s.guillam.review.as_mut().unwrap().draft = TextEdit::new("Meet at the wharf");
        s.guillam.memory = Some((0, TextEdit::new("My edit")));
        latest.followups[0].revision += 1;
        latest.followups[0].state = "scheduled".into();
        latest.revision = 1;
        s.guillam.serial = 2;
        s.guillam.work = Some(Work::Refresh);
        s.guillam_reply(1, Err(api::Error::SignedOut));
        assert!(s.guillam.work.is_some() && s.guillam.error.is_none());
        s.guillam_reply(2, Ok(Reply::Snapshot(latest)));
        assert_eq!(s.guillam.count(), 0);
        let r = s.guillam.review.unwrap();
        assert_eq!(r.item.revision, 1);
        assert_eq!(r.draft.text, "Meet at the wharf");
        let (revision, edit) = s.guillam.memory.unwrap();
        assert_eq!(revision, 0);
        assert_eq!(edit.text, "My edit");
    }

    #[test]
    fn a_refused_scope_and_a_late_page_read_leave_page_edits_alone() {
        let mut s = crate::init();
        sample(&mut s, true);
        let crate::Segment::Run(run) = &mut s.segments[0] else {
            panic!("the walk")
        };
        run.edit.insert("Local edit");
        run.changed = Some(1.0);
        let key = run.key;
        let Some(Load::Ready(page)) = &s.page else {
            panic!("the walk")
        };
        let mut page = page.clone();
        let before = std::mem::replace(&mut page.updated_at, "2027-01-06T00:00:00Z".into());
        s.receive(Msg::ChangedPage("sp_personal".into(), before, Ok(page)));
        s.guillam.work = Some(Work::Refresh);
        s.guillam_reply(0, Err(api::Error::Refused("Sign in again".into())));
        assert_eq!(s.guillam.error.as_deref(), Some("Sign in again"));
        assert!(matches!(s.phase, crate::Phase::SignedIn));
        assert!(s.run_edit(key).text.contains("Local edit"));
    }

    #[test]
    fn a_request_shows_at_once_and_keeps_its_id_until_the_server_has_it() {
        let mut s = crate::init();
        sample(&mut s, true);
        s.api = Some(std::sync::Arc::new(Api::unreachable()));
        // As `send_ask` leaves it, without a window to focus.
        s.guillam.sent = Some(("one".into(), "Buy milk".into()));
        s.guillam.out = true;
        s.guillam.work = Some(Work::Ask);
        s.guillam.ask = TextEdit::new("And then");
        s.guillam_reply(0, Err(api::Error::Other("offline".into())));
        assert!(s.guillam.out && s.guillam.error.is_some());
        assert_eq!(s.guillam.ask.text, "And then", "what's typed since stays");

        // It had arrived: the server's copy takes its place.
        let mut latest = Personal::default();
        latest.turns.push(Request {
            id: "one".into(),
            text: "Buy milk".into(),
            at: "2027-01-05T23:00:00Z".into(),
            turn: Turn {
                status: "done".into(),
                answer: None,
                sources: vec![],
                changes: vec![],
            },
        });
        s.guillam.work = Some(Work::Refresh);
        s.guillam_reply(0, Ok(Reply::Snapshot(latest)));
        assert!(!s.guillam.out && s.guillam.sent.is_none());
        assert_eq!(s.guillam.ask.text, "And then");
    }

    #[test]
    fn deciding_on_one_follow_up_keeps_edits_open_on_another() {
        let mut s = crate::init();
        sample_followups(&mut s);
        s.guillam.view = View::Chat;
        let d = s.guillam.data.clone().unwrap();
        s.guillam.edit(d.followups[0].clone());
        assert_eq!(s.guillam.view, View::FollowUps);
        s.guillam.review.as_mut().unwrap().draft = TextEdit::new("At the wharf");
        // Editing it again from its card in the chat goes back to the edits.
        s.guillam.view = View::Chat;
        s.guillam.edit(d.followups[0].clone());
        for (decided, open) in [("maps", true), ("ferry", false)] {
            s.guillam.decided = decided.into();
            s.guillam.work = Some(Work::Decide);
            s.guillam_reply(0, Ok(Reply::Snapshot(d.clone())));
            let draft = s.guillam.review.as_ref().map(|r| r.draft.text.as_str());
            assert_eq!(draft, open.then_some("At the wharf"));
        }
        assert_eq!(s.guillam.view, View::Chat, "back where Edit was pressed");
    }

    #[test]
    fn cards_from_any_request_are_listed_and_saved_ones_show_only_in_memory() {
        let mut s = crate::init();
        sample_followups(&mut s);
        // Two follow-ups and five cards: two suggested, ready, changed, failed.
        assert_eq!(s.guillam.count(), 7);
        // Tall enough to hold them all.
        let env = rune::Env::new(false, 2.0);
        let mut rt = rune::Runtime::new(s, crate::view::view, (1280.0, 3000.0), env);
        let mut show = |view: View| {
            rt.update(|s, _| s.guillam.view = view);
            for _ in 0..3 {
                rt.frame(1.0 / 60.0);
            }
            [
                "accept/sam-maps",
                "accept/last-ferry",
                "card-source/gaps/pg_3k9x2m7q",
                "dismiss/gaps",
                "dismiss/hot-day",
                "accept/gaps",
                "dismiss/lunch",
                "remembered/lunch",
            ]
            .map(|key| rt.find(key).is_some())
        };
        assert_eq!(
            show(View::FollowUps),
            [true, true, true, true, true, false, false, false]
        );
        assert_eq!(
            show(View::Chat),
            [true, true, false, false, true, false, false, false]
        );
        let mut memory = [false; 8];
        memory[7] = true;
        assert_eq!(show(View::Memory), memory);

        // Corrected in memory, the old words don't show again.
        rt.update(|s, _| s.guillam.data.as_mut().unwrap().memory = "I buy lunch.".into());
        rt.frame(1.0 / 60.0);
        assert!(rt.find("remembered/lunch").is_none());
    }

    #[test]
    fn saving_a_suggestion_keeps_a_memory_edit_thats_been_typed_in() {
        for typed in [true, false] {
            let mut s = crate::init();
            sample_memory(&mut s);
            let mut latest = s.guillam.data.clone().unwrap();
            let words = if typed {
                "My edit"
            } else {
                latest.memory.as_str()
            };
            s.guillam.memory = Some((latest.revision, TextEdit::new(words.to_owned())));
            assert_eq!(s.guillam.memory_unsaved(), typed);
            latest.revision += 1;
            latest.memory.push_str("\nSam looks after the maps.");
            s.guillam.work = Some(Work::Card);
            s.guillam_reply(0, Ok(Reply::Snapshot(latest)));
            let edit = s.guillam.memory.as_ref().map(|(_, e)| e.text.as_str());
            assert_eq!(edit, typed.then_some("My edit"));
        }
    }

    #[test]
    fn a_gist_is_one_short_line() {
        assert_eq!(gist(" Buy milk "), "Buy milk");
        assert_eq!(gist("Buy milk\nand eggs"), "Buy milk…");
        assert_eq!(gist(&"é".repeat(81)), format!("{}…", "é".repeat(80)));
    }
}

//! Private work lives on the server. The phone caches the conversation with
//! its outbox, but not memory or follow-up drafts.

use super::*;
use api::{FollowUp, Personal, Request};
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
}

#[derive(Default)]
pub(super) struct Desk {
    data: Option<Personal>,
    /// Only the last read may land. A write supersedes earlier reads; reads
    /// requested during it wait so an old snapshot can't undo the change.
    serial: u64,
    saving: Option<Write>,
    refresh_after: bool,
    error: Option<String>,
    /// Hold the revision the person actually saw, not the latest on refresh.
    review: Option<FollowUp>,
    due: TextEdit,
    draft: TextEdit,
    memory_revision: Option<u32>,
    memory: TextEdit,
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

    /// How many follow-ups need the person.
    pub(super) fn count(&self) -> usize {
        self.open().filter(|f| actionable(f)).count()
    }

    fn review(&mut self, f: FollowUp) {
        self.memory_revision = None;
        self.due = TextEdit::new(f.due.clone());
        self.draft = TextEdit::new(f.draft.clone());
        self.review = Some(f);
    }

    fn edit_memory(&mut self) {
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
        Some(if self.memory_revision.is_some() {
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
        let n = self.personal.serial;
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
                self.personal.error = None;
                // If a turn finished while the mutation ran, its own newer
                // answer (or Undo) is already local; the next read orders it.
                if !again {
                    history(&mut self.store.asks, std::mem::take(&mut data.turns));
                    self.save();
                    self.send_ask();
                }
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
                    _ => {}
                }
            }
            Err(api::Error::SignedOut) => return self.failed(api::Error::SignedOut),
            Err(error) => {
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

    /// Only rich to-do blocks have stable IDs. Markdown items, including
    /// Markdown embedded on a rich page, have a positional `.n` suffix.
    pub(super) fn can_bring_back(&self, key: &str, typed: &str) -> bool {
        self.api().is_some()
            && self.personal.saving.is_none()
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
        self.personal.review = None;
        self.personal.memory_revision = None;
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
        if self.personal.memory_revision.is_some() {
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

/// The open follow-ups in one line, which opens the first to review, with the
/// others under it. Amber only when one needs the person.
fn open_line(s: &State, key: &'static str, k: &Kit) -> Option<El> {
    let desk = &s.personal;
    let n = desk.count();
    let first = desk.open().min_by_key(|f| !actionable(f))?.clone();
    let (title, color) = if n > 0 {
        (format!("Needs you · {n}"), k.c.warning.fg)
    } else {
        (
            format!("Follow-ups · {}", desk.open().count()),
            k.c.text_muted,
        )
    };
    let line = row()
        .key(key)
        .role("button")
        .label(format!("{title}. Review {}", first.title))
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
                .child(
                    text(first.title.clone())
                        .font(k.ty.body)
                        .color(k.c.text_base)
                        .truncate(),
                ),
        )
        .child(rune::icon(&glyphs::CHEVRON_RIGHT, 14.0).color(k.c.text_muted))
        .on_press(move |s: &mut State, tx: &mut Tx| {
            tx.blur();
            if s.tab != Tab::Ask {
                s.show(Tab::Ask);
            }
            if s.personal.saving.is_none() {
                s.personal.review(first.clone());
            }
        });
    Some(card(vec![line], k))
}

fn review_row(f: &FollowUp, prefix: &str, k: &Kit) -> El {
    let item = f.clone();
    let what = format!("{} · {}", status(f), crate::followup_time(&f.due));
    result_row(format!("{prefix}/{}", f.id), &f.title, &what, false, k).on_press(
        move |s: &mut State, tx: &mut Tx| {
            if s.personal.saving.is_none() {
                tx.blur();
                s.personal.review(item.clone());
            }
        },
    )
}

/// The open follow-ups a request proposed, to review under its answer.
pub(super) fn followups(s: &State, id: &str, k: &Kit) -> Vec<El> {
    s.personal
        .open()
        .filter(|f| f.turn.as_deref() == Some(id))
        .map(|f| review_row(f, "proposal", k))
        .collect()
}

/// Above the conversation: the follow-ups still open, if any.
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
    let (title, body) = if let Some(item) = &desk.review {
        ("Follow-ups", review(s, item, k))
    } else if let (Some(rev), Some(p)) = (desk.memory_revision, &desk.data) {
        ("Memory", memory(desk, p, rev, k))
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
    let back = Button::new("Back to chat")
        .variant(ButtonVariant::GhostMuted)
        .disabled(desk.saving.is_some())
        .on_press(|s: &mut State, tx: &mut Tx| {
            tx.blur();
            s.personal.review = None;
            s.personal.memory_revision = None;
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

fn review(s: &State, f: &FollowUp, k: &Kit) -> El {
    let d = &s.personal;
    let current = d.open().find(|now| now.id == f.id);
    let stale = current.is_none_or(|now| now.revision != f.revision);
    let busy = d.saving.is_some();
    let mut body = col().w_full().gap(12.0);
    let page = |id: &str, label: &str| {
        let space = s
            .store
            .spaces
            .iter()
            .find(|e| e.space.kind == "personal")
            .map_or_else(|| "personal".to_owned(), |e| e.space.id.clone());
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
                s.personal.confirming = true;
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
    let others: Vec<_> = d
        .open()
        .filter(|other| other.id != f.id)
        .map(|other| review_row(other, "review", k))
        .collect();
    if !others.is_empty() {
        body = body
            .child(heading("Other follow-ups", 2.0 * MARGIN, k).pt(4.0))
            .child(card(others, k));
    }
    body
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

fn memory(d: &Desk, p: &Personal, revision: u32, k: &Kit) -> El {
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
                s.personal.confirming = true;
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
                    s.personal.confirming = true;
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
    body.child(card(weekly, k).mt(12.0))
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
        memory: "I live in Sydney. I’m growing vegetables in two raised beds. Keep Saturdays free for the garden.".into(),
        weekly: true,
        brief: Some("4 Jan · 2 open\nGarden: Prune the lemon tree\nTo-dos: Renew passport".into()),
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

/// The conversation with a follow-up to approve under the request for it.
pub(super) fn sample_proposal(s: &mut State) {
    sample_asks(s);
    s.store.asks.pop();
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
}

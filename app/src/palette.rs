//! ⌘K: one box that finds a page by its title or text, and runs any action,
//! each shown with its shortcut. "Move page to…" turns it into a list of
//! where the page shown can go.

use rune::{Color, El, Key, TextEdit, TextStyle, Tx, col, el, row, text};
use rune_kit::{Kit, glyphs};

use crate::api::SearchHit;
use crate::{INBOX, Load, PageDrag, Place, State};

/// Seconds after typing stops before the page text is searched.
const SEARCH_AFTER: f64 = 0.2;
/// Rows of each kind shown at most.
const MAX_PAGES: usize = 8;
const MAX_HITS: usize = 6;
const ROW: f32 = 34.0;

pub struct Palette {
    pub query: TextEdit,
    pub sel: usize,
    /// Picking where the page shown moves to, instead of what to do.
    pub moving: bool,
    /// The query as last seen, and when to search it.
    seen: String,
    due: Option<f64>,
    /// The query last searched, and its hits once they're back.
    pub asked: String,
    pub hits: Vec<SearchHit>,
}

impl Palette {
    pub fn new(moving: bool) -> Palette {
        Palette {
            query: crate::focused(""),
            sel: 0,
            moving,
            seen: String::new(),
            due: None,
            asked: String::new(),
            hits: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    NewPage,
    NewTodo,
    Back,
    Forward,
    MoveTo,
    Archive,
    SaveVersion,
    Reload,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    Go(Place),
    Do(Action),
    /// Move the page shown into this page (`None`: the top of its Space).
    MoveInto(Option<String>),
}

#[derive(Clone, Debug)]
pub struct Item {
    pub label: String,
    /// Where it is: a page's Space and topic, or where its words were found.
    pub detail: String,
    pub shortcut: &'static str,
    pub kind: Kind,
}

/// Whether every word of `query` starts a word in `text`, ignoring case.
fn matches(text: &str, query: &str) -> bool {
    let words: Vec<String> = text
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .map(String::from)
        .collect();
    query
        .to_lowercase()
        .split_whitespace()
        .all(|q| words.iter().any(|w| w.starts_with(q)))
}

/// A search snippet as one plain line: "# Week one\n\n- [ ] **Meet** the
/// team" reads "Week one Meet the team".
fn snippet_line(snippet: &str) -> String {
    snippet
        .replace("**", "")
        .replace("[ ]", "")
        .replace("[x]", "")
        .split_whitespace()
        .filter(|w| !w.chars().all(|c| matches!(c, '#' | '-' | '*' | '>' | '|')))
        .collect::<Vec<_>>()
        .join(" ")
}

impl State {
    pub fn open_palette(&mut self, moving: bool) {
        if moving && self.move_source().is_none() {
            return;
        }
        self.palette = Some(Palette::new(moving));
        self.focus_due = Some("palette-query".into());
    }

    pub fn close_palette(&mut self) {
        self.palette = None;
    }

    /// The page shown, as a page to drag, when the caller may move it.
    fn move_source(&self) -> Option<PageDrag> {
        let (space, _) = self.selected.as_ref()?;
        let Some(Load::Ready(page)) = &self.page else {
            return None;
        };
        self.can_edit_in(space).then(|| PageDrag {
            space: space.clone(),
            id: page.id.clone(),
            path: page.path.clone(),
        })
    }

    pub fn space_name(&self, id: &str) -> String {
        match &self.spaces {
            Load::Ready(spaces) => spaces
                .iter()
                .find(|s| s.id == id)
                .map_or_else(String::new, |s| s.name.clone()),
            _ => String::new(),
        }
    }

    /// "Space · Topic" for a page: where it lives.
    fn page_detail(&self, space: &str, path: &str) -> String {
        let name = self.space_name(space);
        let Some((topic, _)) = path.split_once('/') else {
            return name;
        };
        match self.pages.get(space) {
            Some(Load::Ready(pages)) => match pages.iter().find(|p| p.path == topic) {
                Some(t) => format!("{name} · {}", t.title),
                None => name,
            },
            _ => name,
        }
    }

    /// The page shown when it's a topic the caller may archive.
    pub fn archivable(&self) -> Option<(String, String)> {
        let (space, id) = self.selected.as_ref()?;
        let Some(Load::Ready(page)) = &self.page else {
            return None;
        };
        (!page.path.contains('/') && page.path != INBOX && self.can_edit_in(space))
            .then(|| (space.clone(), id.clone()))
    }

    fn actions(&self) -> Vec<Item> {
        let can_edit_any = matches!(&self.spaces, Load::Ready(spaces)
            if spaces.iter().any(|s| s.role != "viewer"));
        let page_shown = matches!(self.page, Some(Load::Ready(_)));
        let mut list = Vec::new();
        let mut add = |on: bool, label: &str, shortcut: &'static str, action: Action| {
            if on {
                list.push(Item {
                    label: label.into(),
                    detail: String::new(),
                    shortcut,
                    kind: Kind::Do(action),
                });
            }
        };
        add(can_edit_any, "New page", "⌘N", Action::NewPage);
        add(can_edit_any, "New to-do", "⌃⌥T", Action::NewTodo);
        add(!self.back.is_empty(), "Go back", "⌘[", Action::Back);
        add(!self.ahead.is_empty(), "Go forward", "⌘]", Action::Forward);
        add(
            self.move_source().is_some(),
            "Move page to…",
            "",
            Action::MoveTo,
        );
        add(
            self.archivable().is_some(),
            "Archive topic",
            "",
            Action::Archive,
        );
        add(
            page_shown && self.can_edit(),
            "Save a version",
            "⌘S",
            Action::SaveVersion,
        );
        add(true, "Reload", "", Action::Reload);
        if let Load::Ready(spaces) = &self.spaces {
            for space in spaces {
                list.push(Item {
                    label: format!("Go to {}", space.name),
                    detail: "Space".into(),
                    shortcut: "",
                    kind: Kind::Go(Place::Home(space.id.clone())),
                });
            }
        }
        list
    }

    /// Where the page shown can move: the top of its Space, or into a topic.
    fn destinations(&self, query: &str) -> Vec<Item> {
        let Some(drag) = self.move_source() else {
            return Vec::new();
        };
        let mut list = Vec::new();
        if self.page_move_path(&drag, &drag.space, None).is_some() {
            list.push(Item {
                label: format!("Top of {}", self.space_name(&drag.space)),
                detail: "Space".into(),
                shortcut: "",
                kind: Kind::MoveInto(None),
            });
        }
        for (topic, under) in self.topics(&drag.space) {
            // The topic itself, then the pages in it, so a page can go deeper.
            if topic.path == INBOX {
                continue;
            }
            for p in std::iter::once(topic).chain(under) {
                if self
                    .page_move_path(&drag, &drag.space, Some(&p.id))
                    .is_some()
                {
                    list.push(Item {
                        label: p.title.clone(),
                        detail: self.page_detail(&drag.space, &p.path),
                        shortcut: "",
                        kind: Kind::MoveInto(Some(p.id.clone())),
                    });
                }
            }
        }
        list.retain(|i| matches(&i.label, query));
        list
    }

    /// What the palette lists for its query: with none, recent pages and
    /// every action; with one, pages by title, actions, then pages by text.
    pub fn palette_items(&self) -> Vec<Item> {
        let Some(p) = &self.palette else {
            return Vec::new();
        };
        let query = p.query.text.trim();
        if p.moving {
            return self.destinations(query);
        }
        let page_item = |space: &str, id: &str| -> Option<Item> {
            let Some(Load::Ready(pages)) = self.pages.get(space) else {
                return None;
            };
            let page = pages.iter().find(|pg| pg.id == id)?;
            Some(Item {
                label: page.title.clone(),
                detail: self.page_detail(space, &page.path),
                shortcut: "",
                kind: Kind::Go(Place::Page(space.into(), id.into())),
            })
        };
        let mut list: Vec<Item> = Vec::new();
        if query.is_empty() {
            let here = self.here();
            for place in self.back.iter().rev() {
                if let Place::Page(space, id) = place
                    && Some(place) != here.as_ref()
                    && !list.iter().any(|i| i.kind == Kind::Go(place.clone()))
                    && let Some(item) = page_item(space, id)
                {
                    list.push(item);
                }
                if list.len() == 5 {
                    break;
                }
            }
            list.extend(self.actions());
            return list;
        }
        if let Load::Ready(spaces) = &self.spaces {
            let mut titled = Vec::new();
            for space in spaces {
                if let Some(Load::Ready(pages)) = self.pages.get(&space.id) {
                    for page in pages.iter().filter(|pg| matches(&pg.title, query)) {
                        let starts = page.title.to_lowercase().starts_with(&query.to_lowercase());
                        titled.push((!starts, page.title.len(), space.id.clone(), page.id.clone()));
                    }
                }
            }
            titled.sort();
            list.extend(
                titled
                    .iter()
                    .take(MAX_PAGES)
                    .filter_map(|(_, _, space, id)| page_item(space, id)),
            );
        }
        list.extend(
            self.actions()
                .into_iter()
                .filter(|i| matches(&i.label, query)),
        );
        if p.asked == query {
            let hits: Vec<&SearchHit> = p
                .hits
                .iter()
                .filter(|h| {
                    !list
                        .iter()
                        .any(|i| i.kind == Kind::Go(Place::Page(h.space.clone(), h.id.clone())))
                })
                .take(MAX_HITS)
                .collect();
            for hit in hits {
                list.push(Item {
                    label: hit.title.clone(),
                    detail: {
                        let line = snippet_line(&hit.snippet);
                        let line = line
                            .strip_prefix(hit.title.as_str())
                            .unwrap_or(&line)
                            .trim();
                        let place = self.page_detail(&hit.space, &hit.path);
                        if line.is_empty() {
                            place
                        } else {
                            format!("{place} · {line}")
                        }
                    },
                    shortcut: "",
                    kind: Kind::Go(Place::Page(hit.space.clone(), hit.id.clone())),
                });
            }
        }
        list
    }

    /// Up and Down move the highlight, wrapping; Escape closes.
    pub fn palette_key(&mut self, key: &Key) -> bool {
        let n = self.palette_items().len();
        let Some(p) = &mut self.palette else {
            return false;
        };
        match key {
            Key::Down if n > 0 => p.sel = (p.sel + 1) % n,
            Key::Up if n > 0 => p.sel = (p.sel + n - 1) % n,
            Key::Escape => self.palette = None,
            _ => return false,
        }
        true
    }

    /// Runs the highlighted row, or row `i`.
    pub fn palette_run(&mut self, i: Option<usize>) {
        let items = self.palette_items();
        let Some(p) = &self.palette else {
            return;
        };
        let Some(item) = items.get(i.unwrap_or(p.sel).min(items.len().saturating_sub(1))) else {
            return;
        };
        let kind = item.kind.clone();
        self.palette = None;
        match kind {
            Kind::Go(place) => self.go(place),
            Kind::MoveInto(target) => {
                if let Some(drag) = self.move_source() {
                    let space = drag.space.clone();
                    self.move_page(&drag, &space, target.as_deref());
                }
            }
            Kind::Do(action) => match action {
                Action::NewPage => self.new_page(),
                Action::NewTodo => self.open_capture(),
                Action::Back => self.go_back(),
                Action::Forward => self.go_forward(),
                Action::MoveTo => self.open_palette(true),
                Action::Archive => {
                    if let Some((space, id)) = self.archivable() {
                        self.archive_topic(&space, &id);
                    }
                }
                Action::SaveVersion => self.save_now(),
                Action::Reload => self.reload(),
            },
        }
    }

    /// Searches the page text once typing pauses; returns when to look again.
    pub fn palette_poll(&mut self, clock: f64) -> (bool, Option<f64>) {
        let Some(p) = &mut self.palette else {
            return (false, None);
        };
        let query = p.query.text.trim().to_string();
        let mut changed = false;
        if query != p.seen {
            p.seen = query.clone();
            p.sel = 0;
            p.due = Some(clock + SEARCH_AFTER);
            changed = true;
        }
        match p.due {
            Some(due) if clock >= due => {
                p.due = None;
                if p.moving || query == p.asked {
                    return (changed, None);
                }
                if query.chars().count() < 2 {
                    p.asked = query;
                    p.hits.clear();
                    return (true, None);
                }
                self.call(move |api| {
                    let result = api.search(&query);
                    crate::Msg::Searched(query, result)
                });
                (changed, None)
            }
            due => (changed, due),
        }
    }

    pub fn searched(&mut self, query: String, hits: Vec<SearchHit>) {
        if let Some(p) = &mut self.palette
            && p.query.text.trim() == query
        {
            p.asked = query;
            p.hits = hits;
        }
    }
}

pub fn view(s: &State, p: &Palette, k: &Kit, layer: &mut Vec<El>) {
    let c = &k.c;
    let items = s.palette_items();
    let sel = p.sel.min(items.len().saturating_sub(1));
    let input = rune_kit::TextInput::new(&p.query)
        .label(if p.moving { "Move to" } else { "Search or run" })
        .placeholder(if p.moving {
            "Move this page to…"
        } else {
            "Find a page or run an action…"
        })
        .on_edit(|s: &mut State| match &mut s.palette {
            Some(p) => &mut p.query,
            None => &mut s.scratch,
        })
        .on_submit(|s: &mut State, _: &mut Tx| s.palette_run(None))
        .on_key(|s: &mut State, ev, _| s.palette_key(&ev.key))
        .build(k)
        .key("palette-query")
        .w_full();
    let mut list = col().key("palette-list").w_full().gap(1.0).padding(6.0);
    if items.is_empty() {
        let empty = if p.moving {
            "Nowhere else this page can go."
        } else if p.query.text.trim() != p.asked {
            "Searching…"
        } else {
            "No pages or actions match."
        };
        list = list.child(
            row()
                .h(ROW)
                .px(10.0)
                .center_y()
                .child(text(empty).font(k.ty.small).color(c.text_faint)),
        );
    }
    let mono = TextStyle {
        family: rune::Family::Mono,
        ..k.ty.small
    };
    for (i, item) in items.iter().enumerate() {
        let glyph = match &item.kind {
            Kind::Go(Place::Page(..)) | Kind::MoveInto(Some(_)) => &glyphs::FILE_TEXT,
            Kind::Go(Place::Home(_)) | Kind::MoveInto(None) => &glyphs::FOLDER,
            Kind::Do(Action::NewPage | Action::NewTodo) => &glyphs::PLUS,
            Kind::Do(Action::Back) => &glyphs::CHEVRON_LEFT,
            Kind::Do(Action::Forward) => &glyphs::CHEVRON_RIGHT,
            Kind::Do(_) => &glyphs::CARET_RIGHT,
        };
        let mut line = row()
            .key(format!("palette/{i}"))
            .role("option")
            .label(item.label.clone())
            .w_full()
            .h(ROW)
            .px(10.0)
            .gap(10.0)
            .radius(6.0)
            .center_y()
            .fill(if i == sel {
                c.layer_03
            } else {
                Color::TRANSPARENT
            })
            .hover_fill(c.layer_02)
            .child(rune::icon(glyph, 15.0).color(c.icon_faint))
            .child(
                text(item.label.clone())
                    .font(k.ty.ui)
                    .color(c.text_base)
                    .truncate()
                    .shrink(),
            );
        if !item.detail.is_empty() {
            line = line.child(
                text(item.detail.clone())
                    .font(k.ty.small)
                    .color(c.text_faint)
                    .truncate()
                    .shrink()
                    .grow(1.0),
            );
        } else {
            line = line.child(el().grow(1.0));
        }
        if !item.shortcut.is_empty() {
            line = line.child(text(item.shortcut).font(mono).color(c.text_faint));
        }
        list = list.child(line.on_press(move |s: &mut State| s.palette_run(Some(i))));
    }
    rune_kit::Dialog::new("palette", "Search or run")
        .open(true)
        .header(false)
        .width(600.0)
        // A steady height, so the box doesn't jump as results come and go.
        .height(440.0)
        .body_padded(false)
        .click_outside(true)
        .on_close(|s: &mut State| s.close_palette())
        .child(
            col()
                .w_full()
                .h_full()
                .child(row().w_full().padding(10.0).child(input))
                .child(el().w_full().h(1.0).fill(c.border_base))
                .child(
                    list.grow(1.0)
                        .min_h(0.0)
                        .scroll(rune::ScrollSpec::default()),
                ),
        )
        .build(k, layer);
}

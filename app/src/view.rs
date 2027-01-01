//! The window: a sign-in screen, then a sidebar of Spaces and their page
//! trees beside the desk, where the chat and the page share the room. The page
//! has rich editors for its text, with a formatting bar, and objects (images,
//! tables…) rendered as Markdown.

use rune::{
    Block, Color, Cursor, Cx, Drag, DragPayload, El, Key, Mark, PayloadHoverPhase, PillStyle,
    PointerEvent, RichStyle, ScrollSpec, TextEdit, TextHighlight, TextStyle, Tx, col, el, row,
    text,
};
use rune_kit::shell::{
    MinApplies, SidebarHeader, SidebarPeek, SidebarRow, SplitPane, SplitView, Toolbar,
};
use rune_kit::{
    Button, ButtonVariant, ControlSize, IconButton, IconButtonVariant, Kit, Markdown, MenuItem,
    TextArea, TextInput, glyphs,
};

use crate::slash::Trigger;
use crate::table::Table;
use crate::{Editing, Front, Load, Moving, PageDrag, Phase, Run, Segment, State, TableOp, guillam};

/// Registry paper around the page, overcoat ink and tweed secondary text.
/// Tie blue is for focus and the fold in the mark, amber only for Needs you.
fn theme(dark: bool) -> Kit {
    let pair = |light, night| Color::srgb(if dark { night } else { light });
    let paper = pair(0xf4f1ea, 0x1c2330);
    let ink = pair(0x1c2330, 0xece8df);
    let mut k = Kit::from_palette_focus(
        rune_kit::PaletteSeed {
            bg: paper,
            fg: ink,
            accent: ink,
        },
        rune_kit::PaletteFocus::Custom(pair(0x3586cf, 0xa8c3dc)),
    );
    k.c.bg_deep = paper;
    k.c.bg_base = pair(0xffffff, 0x222a38);
    k.c.bg_button_neutral = k.c.bg_base;
    k.c.layer_01 = paper;
    k.c.layer_03 = pair(0xebe6db, 0x2e3748);
    k.c.border_base = pair(0xe1dccf, 0x343e50);
    k.c.border_muted = k.c.border_base;
    k.c.text_muted = pair(0x6b5a47, 0xb8b2a6);
    k.c.text_faint = k.c.text_muted;
    k.c.icon_muted = k.c.text_muted;
    k.c.warning.fg = pair(0xa14f00, 0xe5a052);
    // A switch that's on has an ink track, and the palette's knob is ink too.
    k.c.knob_on = k.c.bg_base;
    k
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
        .center_y()
        .gap(5.0)
        .child(el().size(24.0, 24.0).shape(fold).a11y_hidden())
        .child(
            text("GUILLAM")
                .font(k.ty.text_xsmall_medium.tracking(2.88))
                .color(k.c.text_base),
        )
}

pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    let k = theme(cx.system_dark());
    cx.focus_ring(2.0, 2.0, k.c.border_focus);
    match &s.phase {
        Phase::SignedIn => signed_in(s, cx, &k),
        phase => sign_in(s, phase, &k),
    }
}

fn sign_in(s: &State, phase: &Phase, k: &Kit) -> El {
    let c = &k.c;
    let mut card = col()
        .w_full()
        .max_w(380.0)
        .gap(14.0)
        .child(wordmark(k))
        .child(
            text("Sign in to your Spaces and pages.")
                .font(k.ty.ui)
                .color(c.text_muted)
                .wrap(),
        );
    match phase {
        Phase::Starting => {
            card = card.child(text("Opening…").font(k.ty.ui).color(c.text_faint));
        }
        Phase::SigningIn { url } => {
            card = card.child(
                text("Finish signing in in your browser, then come back here.")
                    .key("signing-in")
                    .font(k.ty.ui)
                    .color(c.text_base)
                    .wrap(),
            );
            if let Some(url) = url {
                card = card.child(
                    text(format!("If no browser opened, visit {url}"))
                        .font(k.ty.small)
                        .color(c.text_faint)
                        .wrap(),
                );
            }
        }
        Phase::SignedOut { error } => {
            card = card
                .child(
                    TextInput::new(&s.server)
                        .label("Server")
                        .placeholder("https://notes.example.com")
                        .on_edit(|s: &mut State| &mut s.server)
                        .on_submit(|s: &mut State, _| s.sign_in())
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
            if let Some(error) = error {
                card = card.child(
                    text(error.clone())
                        .key("error")
                        .font(k.ty.small)
                        .color(c.text_accent)
                        .wrap(),
                );
            }
        }
        Phase::SignedIn => {}
    }
    col()
        .w_full()
        .h_full()
        .center()
        .padding(24.0)
        .fill(c.bg_deep)
        .child(card)
}

/// The narrowest chat or a page reads well at. With less room than both need,
/// the window shows one of them at a time.
const SIDE_MIN: f32 = 360.0;
/// The space around the panel that holds them.
const FRAME: f32 = 8.0;

/// What the window gives its room to: chat, the page, or both where they fit.
/// Chat keeps its count in sight while it's out of view.
fn desk_control(s: &State, roomy: bool, k: &Kit) -> El {
    use rune_kit::SegmentedControl;
    let both = s.desk.both && roomy;
    let chat_hidden = !both && s.desk.front == Front::Page;
    let n = s.guillam.count();
    let (labels, keys, selected): (&[&str], &[&str], usize) = if roomy {
        let on = match s.desk.front {
            _ if both => 1,
            Front::Chat => 0,
            Front::Page => 2,
        };
        (
            &["Chat", "Both", "Page"],
            &["view/chat", "view/both", "view/page"],
            on,
        )
    } else {
        let on = usize::from(s.desk.front == Front::Page);
        (&["Chat", "Page"], &["view/chat", "view/page"], on)
    };
    let mut control = SegmentedControl::new(labels, Some(selected))
        .label("Show")
        .width(Some(66.0 * labels.len() as f32))
        .on_pick(move |s: &mut State, i: usize, tx: &mut Tx| {
            match (roomy, i) {
                (true, 0) => s.show_chat_alone(),
                (true, 1) => s.desk.both = true,
                (true, _) => s.show_page_alone(),
                // Widened again, the window goes back to showing both.
                (false, 0) => s.desk.front = Front::Chat,
                (false, _) => s.desk.front = Front::Page,
            }
            if i == 0 {
                tx.focus("ask", false);
            }
        });
    for (i, key) in keys.iter().enumerate() {
        control = control.segment_key(i, *key);
    }
    if chat_hidden && n > 0 {
        control = control
            .trailing(
                0,
                text(n.to_string())
                    .font(k.ty.ui_medium)
                    .color(k.c.warning.fg),
            )
            .description(0, format!("Needs you: {n}"));
    }
    control.build(k)
}

/// Changes the page's format. It sits with the page, not the window.
fn convert_button(page: &crate::api::Page, k: &Kit) -> El {
    let (label, to) = if page.is_rich() {
        ("Make simple", "simple")
    } else {
        ("Make rich", "rich")
    };
    Button::new(label)
        .control_size(ControlSize::Small)
        .variant(ButtonVariant::GhostMuted)
        .on_press(move |s: &mut State| s.convert(to, false))
        .build(k)
        .key("convert")
}

fn signed_in(s: &State, cx: &mut Cx<State>, k: &Kit) -> El {
    let both_min = 2.0 * SIDE_MIN + 1.0;
    let roomy = cx.window_width() >= both_min + 2.0 * FRAME;
    let both = s.desk.both && roomy;
    let chat = both || s.desk.front == Front::Chat;
    let page = both || s.desk.front == Front::Page;
    let toolbar = Toolbar::new()
        .label("Guillam")
        .leading(wordmark(k))
        .trailing(
            row()
                .gap(4.0)
                .center_y()
                .child(
                    Button::new("New page")
                        .variant(ButtonVariant::GhostMuted)
                        .on_press(|s: &mut State| s.new_page())
                        .build(k)
                        .key("new-page")
                        // Typing while the page is created mustn't press it again.
                        .focusable(false),
                )
                .child(
                    Button::new("Reload")
                        .variant(ButtonVariant::GhostMuted)
                        .on_press(|s: &mut State| {
                            s.reload();
                            s.refresh_guillam();
                        })
                        .build(k)
                        .key("reload"),
                )
                .child(el().w(4.0))
                .child(desk_control(s, roomy, k)),
        );
    // The focused run's caret line (its y in the run box and height): its
    // grip sits beside it, and the formatting bar above a selection on it.
    let caret = s.active.filter(|_| s.can_edit()).and_then(|key| {
        let caret = cx.caret(&format!("run/{key}"))?;
        let field = cx.window_layout(&format!("run/{key}"))?;
        let boxed = cx.window_layout(&format!("runbox/{key}"))?;
        // The caret's y is the field's own; the grip's is the run box's.
        let y = if caret[1] >= field[1] {
            caret[1] - boxed[1]
        } else {
            caret[1] + field[1] - boxed[1]
        };
        Some((key, y, caret[3]))
    });
    let mut layer = Vec::new();
    let chat_side = if chat {
        guillam::view(s, k, &mut layer)
    } else {
        el()
    };
    let page_side = match &s.home {
        _ if !page => el(),
        Some(home) => home_view(s, home, k, &mut layer),
        None => main(s, k, caret),
    };
    // The same split even when one side has it all, so the page keeps its
    // place and scroll as the chat comes and goes.
    let share = match (both, chat) {
        (true, _) => s.desk.share,
        (_, true) => 1.0,
        _ => 0.0,
    };
    let split = SplitPane::horizontal(share, chat_side, page_side)
        .key("desk")
        .label("Resize chat and page");
    let panel = if both {
        split
            .min_sizes(SIDE_MIN, SIDE_MIN)
            .handle_size(10.0)
            .divider_color(k.c.border_base)
            .hover_color(k.c.text_muted)
            .active_color(k.c.text_base)
            .tab_stop(true)
            .on_change(|s: &mut State, share: f32| s.desk.share = share)
            .on_double_press(|s: &mut State| s.desk.share = crate::Desk::default().share)
    } else {
        split
            .min_applies(MinApplies::Changes)
            .divider_width(0.0)
            .disabled(true)
    }
    .build(k);
    if let Some(p) = &s.palette {
        crate::palette::view(s, p, k, &mut layer);
    }
    if let Some(capture) = &s.capture {
        capture_view(capture, k, &mut layer);
    }
    if let Some(undo) = &s.undo {
        layer.push(
            rune_kit::ToastRegion::new()
                .toast(
                    rune_kit::Toast::custom(
                        "undo",
                        row()
                            .w_full()
                            .gap(12.0)
                            .center_y()
                            .child(
                                text(undo.notice.clone())
                                    .key("undo-notice")
                                    .font(k.ty.ui)
                                    .color(k.c.text_base)
                                    .wrap()
                                    .grow(1.0)
                                    .shrink(),
                            )
                            .child(
                                Button::new("Undo")
                                    .variant(ButtonVariant::Neutral)
                                    .control_size(ControlSize::Small)
                                    .on_press(|s: &mut State| s.undo())
                                    .build(k)
                                    .key("undo-button"),
                            ),
                    )
                    .width(480.0)
                    .on_hover_change(|s: &mut State, held, _| s.hold_undo(held))
                    .build(k),
                )
                .build(k),
        );
    }
    let split = SplitView::new(panel)
        .sidebar(&s.sidebar, |s: &mut State| &mut s.sidebar, sidebar(s, k))
        // A narrow window puts the sidebar over the panel, on its button.
        .main_min_width(if both { both_min } else { 480.0 })
        .sidebar_peek(SidebarPeek::new())
        .region_labels("Spaces", "")
        .grip_labels("Resize Spaces", "")
        .grip_tab_stop(true)
        .toolbar(toolbar)
        .titlebar_inset(cx.titlebar_inset())
        .frame_inset(FRAME)
        .reduced_motion(cx.is_reduced_motion())
        .build(k);
    rune_kit::root(split, layer)
}

fn sidebar(s: &State, k: &Kit) -> El {
    let c = &k.c;
    let mut list = rune_kit::shell::Sidebar::new()
        .label("Spaces")
        .inset(0.0)
        .row_gap(2.0);
    let email =
        s.me.as_ref()
            .map_or_else(String::new, |me| me.email.clone());
    list = list.footer(
        row()
            .w_full()
            .h(32.0)
            .pl(10.0)
            .pr(4.0)
            .gap(4.0)
            .center_y()
            .child(
                text(email)
                    .key("me")
                    .font(k.ty.ui)
                    .color(c.text_muted)
                    .truncate()
                    .grow(1.0)
                    .min_w(0.0),
            )
            .child(
                Button::new("Sign out")
                    .control_size(ControlSize::Small)
                    .variant(ButtonVariant::GhostMuted)
                    .on_press(|s: &mut State| s.sign_out(None))
                    .build(k)
                    .key("sign-out"),
            ),
    );
    let spaces = match &s.spaces {
        Load::Ready(spaces) => spaces,
        Load::Loading => return list.child(note("Loading Spaces…", k)).build(k),
        Load::Failed(error) => return list.child(note(error, k)).build(k),
    };
    if spaces.is_empty() {
        list = list.child(note("No Spaces yet.", k));
    }
    for space in spaces {
        let collapsed = s.collapsed.contains(&space.id);
        let name = if space.kind == "personal" {
            format!("{} (personal)", space.name)
        } else {
            space.name.clone()
        };
        let id = space.id.clone();
        let mut header = SidebarHeader::new(name.clone())
            .collapsed(collapsed)
            .on_toggle(move |s: &mut State, _| s.press_space(&id));
        if space.role != "viewer" {
            let id = space.id.clone();
            header = header.action(
                add_button(k, "New topic")
                    .on_press(move |s: &mut State| s.start_naming(&id, None))
                    .build(k)
                    .key(format!("new-topic/{}", space.id)),
            );
        }
        let mut rows = Vec::new();
        let home_shown = s.home.as_ref().is_some_and(|h| h.space == space.id);
        // A new topic is named on its Space's home when that's shown.
        let naming = s
            .naming
            .as_ref()
            .filter(|n| n.space == space.id && !(home_shown && n.parent.is_none()));
        match s.pages.get(&space.id) {
            Some(Load::Ready(pages)) => {
                header = header.count(pages.len());
                if pages.is_empty() {
                    rows.push(note("No pages.", k));
                }
                // By path segment, so `a/b` follows `a` even when `a-c` exists
                // (the server sorts by the whole path, where `-` comes before `/`).
                let mut pages: Vec<_> = pages.iter().collect();
                pages.sort_by(|a, b| a.path.split('/').cmp(b.path.split('/')));
                let naming_after = naming.and_then(|n| n.parent.as_deref()).and_then(|pp| {
                    let inside = format!("{pp}/");
                    pages
                        .iter()
                        .rposition(|p| p.path == pp || p.path.starts_with(&inside))
                });
                for (i, page) in pages.iter().copied().enumerate() {
                    let selected = s
                        .selected
                        .as_ref()
                        .is_some_and(|(sp, pg)| sp == &space.id && pg == &page.id);
                    let (sp, pg) = (space.id.clone(), page.id.clone());
                    // The tree comes from paths: `a/b` sits under `a`.
                    let depth = page.path.matches('/').count().min(6) as u8;
                    let mut row = SidebarRow::new(page.title.clone())
                        .icon(&glyphs::FILE_TEXT)
                        .depth(depth)
                        .height(28.0)
                        .selected(selected)
                        .on_select(move |s: &mut State, _| {
                            s.reveal_page();
                            s.select(sp.clone(), pg.clone());
                        });
                    // The page shown can take pages under it (paths go 8 deep).
                    if selected && space.role != "viewer" && depth < 7 {
                        let (sp, path) = (space.id.clone(), page.path.clone());
                        row = row.trailing(
                            add_button(k, "New page inside")
                                .on_press(move |s: &mut State| {
                                    s.start_naming(&sp, Some(path.clone()))
                                })
                                .build(k)
                                .key(format!("new-inside/{}", page.id)),
                        );
                    }
                    let mut row = page_target(
                        s,
                        row.build(k).key(format!("page/{}/{}", space.id, page.id)),
                        &space.id,
                        Some(&page.id),
                        k,
                    );
                    if space.role != "viewer" {
                        row = row
                            .drag_payload(PageDrag {
                                space: space.id.clone(),
                                id: page.id.clone(),
                                path: page.path.clone(),
                            })
                            .drag_preview_label(page.title.clone())
                            .on_payload_drag_end(|s: &mut State, _, _| s.page_drop = None);
                    }
                    rows.push(row);
                    // A page named under another shows after it and the pages
                    // already under it.
                    if let Some(n) = naming.filter(|_| Some(i) == naming_after) {
                        let parent_depth =
                            n.parent.as_deref().map_or(0, |p| p.matches('/').count());
                        rows.push(naming_row(n, (parent_depth + 1).min(7) as u8, k));
                    }
                }
                if let Some(n) = naming.filter(|n| n.parent.is_none()) {
                    rows.push(naming_row(n, 0, k));
                }
            }
            Some(Load::Failed(error)) => rows.push(note(error, k)),
            _ => rows.push(note("Loading pages…", k)),
        }
        // rune-kit's `SidebarSection`, with a header that takes pages
        // dragged to the top of the Space.
        let mut header = header.build(k).key("space-header");
        if home_shown {
            header = header.fill(k.c.pressed).radius(k.radius.md);
        }
        let header = page_target(s, header, &space.id, None, k);
        let mut section = col()
            .key(format!("space/{}", space.id))
            .role("group")
            .label(name)
            .w_full()
            .gap(2.0)
            .motion(k.motion.disclosure)
            .child(header.sticky_top(0.0));
        if !collapsed {
            section = section.children(rows);
        }
        list = list.child(section);
    }
    let _ = c;
    list.build(k)
}

/// Makes `e` take a page dragged in `space`'s sidebar, to move inside the
/// page `target` (`None`: to the top), outlined while one would land there.
/// Pages that can't go there pass it by.
fn page_target(s: &State, e: El, space: &str, target: Option<&str>, k: &Kit) -> El {
    let here = Some((space.to_string(), target.map(String::from)));
    let e = if s.page_drop == here {
        e.border(1.5, k.c.text_accent)
    } else {
        e
    };
    let (accepts, hover) = (here.clone(), here.clone());
    e.accepts_payload(move |s: &State, p: &DragPayload| {
        let (space, target) = accepts.as_ref().unwrap();
        p.downcast_ref::<PageDrag>()
            .is_some_and(|d| s.page_move_path(d, space, target.as_deref()).is_some())
    })
    .on_payload_hover(move |s: &mut State, h, _| {
        if h.phase() != PayloadHoverPhase::Leave {
            s.page_drop = hover.clone();
        } else if s.page_drop == hover {
            s.page_drop = None;
        }
    })
    .on_payload_drop_as(move |s: &mut State, d: &PageDrag, _, _| {
        let (space, target) = here.as_ref().unwrap();
        s.move_page(d, space, target.as_deref());
    })
}

/// A Space's home: its topics with what each holds, to open, rename,
/// archive and restore, and a button for a new one.
fn home_view(s: &State, home: &crate::Home, k: &Kit, layer: &mut Vec<El>) -> El {
    let c = &k.c;
    let space = match &s.spaces {
        Load::Ready(spaces) => spaces.iter().find(|sp| sp.id == home.space),
        _ => None,
    };
    let editor = space.is_some_and(|sp| sp.role != "viewer");
    let name = space.map_or_else(String::new, |sp| sp.name.clone());
    let mut head = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .child(
            text(name)
                .key("home-title")
                .font(TextStyle {
                    size: 20.0,
                    line_height: 28.0,
                    ..k.ty.ui_medium
                })
                .color(c.text_base)
                .truncate()
                .shrink(),
        )
        .child(el().grow(1.0));
    if editor {
        let sp = home.space.clone();
        head = head.child(
            Button::new("New topic")
                .icon(&glyphs::PLUS)
                .control_size(ControlSize::Small)
                .variant(ButtonVariant::Contrast)
                .on_press(move |s: &mut State| s.start_naming(&sp, None))
                .build(k)
                .key("home-new-topic"),
        );
    }
    let mut column = col().w_full().max_w(736.0).gap(0.0).child(head.pb(16.0));
    if let Some(notice) = &s.notice {
        column = column.child(
            text(notice.clone())
                .key("notice")
                .font(k.ty.small)
                .color(c.text_base)
                .wrap()
                .w_full()
                .padding(10.0)
                .radius(8.0)
                .fill(c.layer_02)
                .mb(12.0),
        );
    }
    let mono = TextStyle {
        family: rune::Family::Mono,
        ..k.ty.small
    };
    let num = |v: String, key: String| {
        row()
            .w(64.0)
            .child(el().grow(1.0))
            .child(text(v).key(key).font(mono).color(c.text_muted))
    };
    column = column.child(
        row()
            .w_full()
            .px(4.0)
            .pb(6.0)
            .gap(8.0)
            .child(el().w(20.0))
            .child(text("Topic").font(mono).color(c.text_faint).grow(1.0))
            .child(
                row()
                    .w(64.0)
                    .child(el().grow(1.0))
                    .child(text("Pages").font(mono).color(c.text_faint)),
            )
            .child(
                row()
                    .w(64.0)
                    .child(el().grow(1.0))
                    .child(text("To-dos").font(mono).color(c.text_faint)),
            )
            .child(
                row()
                    .w(72.0)
                    .child(el().grow(1.0))
                    .child(text("Updated").font(mono).color(c.text_faint)),
            )
            .child(el().w(28.0)),
    );
    let year = crate::this_year();
    let topics = s.topics(&home.space);
    if topics.is_empty() {
        column = column.child(
            text(
                if matches!(s.pages.get(&home.space), Some(Load::Ready(_))) {
                    "No topics yet."
                } else {
                    "Loading topics…"
                },
            )
            .font(k.ty.small)
            .color(c.text_faint)
            .py(8.0),
        );
    }
    for (topic, under) in topics {
        let id = topic.id.clone();
        let inbox = topic.path == crate::INBOX;
        let open = home.open.contains(&topic.id);
        let todos = home.todos.as_ref().map_or("–".to_string(), |t| {
            t.get(&topic.path).copied().unwrap_or(0).to_string()
        });
        let disclosure: El = if under.is_empty() {
            el().w(20.0)
        } else {
            let i = id.clone();
            IconButton::new(if open {
                &glyphs::CHEVRON_DOWN
            } else {
                &glyphs::CHEVRON_RIGHT
            })
            .control_size(ControlSize::Small)
            .variant(IconButtonVariant::GhostMuted)
            .label(if open { "Hide pages" } else { "Show pages" })
            .on_press(move |s: &mut State| s.toggle_topic(&i))
            .build(k)
            .key(format!("topic-open/{id}"))
        };
        let caption = if inbox {
            Some("To-dos with no topic".to_string())
        } else {
            topic
                .updated_by
                .as_deref()
                .filter(|by| by.starts_with("Assistant for"))
                .map(|_| "Updated by your assistant".to_string())
        };
        let renaming = home.renaming.as_ref().filter(|(r, _)| *r == topic.id);
        let name: El = match renaming {
            Some((_, edit)) => rune::text_input(edit, k.ty.ui)
                .key(format!("topic-name/{id}"))
                .label("Topic name")
                .single_line()
                .color(c.text_base)
                .caret(c.text_base, k.selection())
                .on_edit(|s: &mut State| s.renaming_edit())
                .on_submit(|s: &mut State, _| s.finish_renaming())
                .on_input_key(|s: &mut State, ev, _| {
                    let esc = ev.key == Key::Escape;
                    if esc {
                        s.cancel_renaming();
                    }
                    esc
                })
                .w_full()
                .px(4.0)
                .py(2.0)
                .radius(4.0)
                .border(1.0, c.border_strong),
            None => {
                let (sp, pg) = (home.space.clone(), id.clone());
                let mut lines = col().min_w(0.0).child(
                    text(topic.title.clone())
                        .font(TextStyle {
                            weight: 500.0,
                            ..k.ty.ui
                        })
                        .color(c.text_base)
                        .truncate(),
                );
                if let Some(caption) = caption {
                    lines = lines.child(text(caption).font(k.ty.small).color(c.text_faint));
                }
                k.interactive(lines.key(format!("topic/{id}")))
                    .role("link")
                    .label(topic.title.clone())
                    .on_press(move |s: &mut State| s.select(sp.clone(), pg.clone()))
            }
        };
        let mut line = row()
            .key(format!("topic-row/{id}"))
            .w_full()
            .px(4.0)
            .py(6.0)
            .gap(8.0)
            .center_y()
            .child(disclosure)
            .child(col().grow(1.0).min_w(0.0).child(name))
            .child(num(under.len().to_string(), format!("topic-pages/{id}")))
            .child(num(todos.clone(), format!("topic-todos/{id}")))
            .child(
                row().w(72.0).child(el().grow(1.0)).child(
                    text(crate::sydney_date(&topic.updated_at, year))
                        .font(k.ty.small)
                        .color(c.text_faint),
                ),
            );
        if editor && !inbox {
            let (i, j, sp, path) = (
                id.clone(),
                id.clone(),
                home.space.clone(),
                topic.path.clone(),
            );
            let (r, a, asp) = (id.clone(), id.clone(), home.space.clone());
            let trigger = Button::new(format!("Actions for {}", topic.title))
                .label_with(|font, ink| text("···").font(font).color(ink))
                .control_size(ControlSize::Small)
                .variant(ButtonVariant::GhostMuted)
                .on_press(move |s: &mut State| s.topic_menu(Some(i.clone())))
                .build(k)
                .key(format!("topic-actions/{id}"));
            let menu = rune_kit::Menu::new(format!("topic-menu/{id}"))
                .label(format!("Actions for {}", topic.title))
                .trigger(trigger)
                .item(MenuItem::new("Rename").on_select(move |s: &mut State| s.start_renaming(&r)))
                .item(
                    MenuItem::new("New page inside").on_select(move |s: &mut State| {
                        s.topic_menu(None);
                        s.start_naming(&sp, Some(path.clone()));
                    }),
                )
                .separator()
                .item(
                    MenuItem::new("Archive topic")
                        .danger(true)
                        .on_select(move |s: &mut State| s.archive_topic(&asp, &a)),
                )
                .open(home.menu.as_deref() == Some(j.as_str()))
                .on_close(|s: &mut State| s.topic_menu(None))
                .build(k, layer);
            line = line.child(row().w(28.0).child(menu));
        } else {
            line = line.child(el().w(28.0));
        }
        column = column.child(hairline(k)).child(line);
        if open {
            let depth = topic.path.matches('/').count();
            for page in under {
                let (sp, pg) = (home.space.clone(), page.id.clone());
                let indent = (page.path.matches('/').count() - depth) as f32 * 16.0;
                column = column.child(
                    k.interactive(
                        row()
                            .key(format!("topic-page/{}", page.id))
                            .w_full()
                            .pl(32.0 + indent)
                            .py(3.0)
                            .gap(6.0)
                            .center_y()
                            .radius(4.0)
                            .child(rune::icon(&glyphs::FILE_TEXT, 14.0).color(c.icon_faint))
                            .child(
                                text(page.title.clone())
                                    .font(k.ty.ui)
                                    .color(c.text_muted)
                                    .truncate(),
                            ),
                    )
                    .role("link")
                    .label(page.title.clone())
                    .on_press(move |s: &mut State| s.select(sp.clone(), pg.clone())),
                );
            }
        }
    }
    if let Some(n) = s
        .naming
        .as_ref()
        .filter(|n| n.space == home.space && n.parent.is_none())
    {
        column = column.child(
            col()
                .w_full()
                .py(4.0)
                .child(hairline(k))
                .child(naming_row(n, 0, k)),
        );
    }
    let archived: Vec<_> = home
        .archived
        .iter()
        .flatten()
        .filter(|p| !p.path.contains('/'))
        .collect();
    if !archived.is_empty() {
        let label = format!("Archived topics ({})", archived.len());
        column = column.child(
            row().w_full().pt(20.0).child(
                Button::new(label)
                    .icon(if home.show_archived {
                        &glyphs::CHEVRON_DOWN
                    } else {
                        &glyphs::CHEVRON_RIGHT
                    })
                    .control_size(ControlSize::Small)
                    .variant(ButtonVariant::GhostMuted)
                    .on_press(|s: &mut State| s.toggle_archived())
                    .build(k)
                    .key("show-archived"),
            ),
        );
        if home.show_archived {
            for topic in archived {
                let (id, sp) = (topic.id.clone(), home.space.clone());
                let mut line = row()
                    .key(format!("archived/{id}"))
                    .w_full()
                    .px(4.0)
                    .py(4.0)
                    .gap(8.0)
                    .center_y()
                    .child(el().w(20.0))
                    .child(
                        text(topic.title.clone())
                            .font(k.ty.ui)
                            .color(c.text_muted)
                            .truncate()
                            .grow(1.0),
                    )
                    .child(
                        text(crate::sydney_date(&topic.updated_at, year))
                            .font(k.ty.small)
                            .color(c.text_faint),
                    );
                if editor {
                    line = line.child(
                        Button::new("Restore")
                            .control_size(ControlSize::Small)
                            .variant(ButtonVariant::Ghost)
                            .on_press(move |s: &mut State| s.restore_topic(&sp, &id))
                            .build(k)
                            .key(format!("restore/{}", topic.id)),
                    );
                }
                column = column.child(line);
            }
        }
    }
    col()
        .key("home")
        .w_full()
        .h_full()
        .scroll(ScrollSpec::default())
        .child(
            row()
                .w_full()
                .px(40.0)
                .py(24.0)
                .child(el().grow(1.0))
                .child(column)
                .child(el().grow(1.0)),
        )
}

/// Quick capture: a to-do field over the window. Return adds and stays
/// open for the next one; Escape closes it.
fn capture_view(capture: &crate::Capture, k: &Kit, layer: &mut Vec<El>) {
    let c = &k.c;
    let goes = match &capture.topic {
        Some((_, _, title)) => format!("Adds to {title}"),
        None => "Adds to To-dos".to_string(),
    };
    let field = TextInput::new(&capture.edit)
        .label("New to-do")
        .placeholder("Add a to-do")
        .on_edit(|s: &mut State| s.capture_edit())
        .on_submit(|s: &mut State, _: &mut Tx| s.capture_submit())
        .on_key(|s: &mut State, ev, _| {
            let esc = ev.key == Key::Escape;
            if esc {
                s.close_capture();
            }
            esc
        })
        .build(k)
        .key("capture-text")
        .w_full();
    let mut body = col().w_full().gap(8.0).padding(12.0).child(field).child(
        row()
            .w_full()
            .px(2.0)
            .child(
                text(goes)
                    .key("capture-goes")
                    .font(k.ty.small)
                    .color(c.text_muted),
            )
            .child(el().grow(1.0))
            .child(
                text("Return adds · Esc closes")
                    .font(k.ty.small)
                    .color(c.text_faint),
            ),
    );
    for (i, added) in capture.added.iter().enumerate() {
        body = body.child(
            row()
                .key(format!("capture-added/{i}"))
                .px(2.0)
                .gap(6.0)
                .center_y()
                .child(rune::icon(&glyphs::CHECK, 14.0).color(c.icon_faint))
                .child(
                    text(added.clone())
                        .font(k.ty.small)
                        .color(c.text_muted)
                        .truncate(),
                ),
        );
    }
    if let Some(error) = &capture.error {
        body = body.child(
            text(error.clone())
                .key("capture-error")
                .font(k.ty.small)
                .color(c.text_accent)
                .wrap()
                .px(2.0),
        );
    }
    rune_kit::Dialog::new("capture", "New to-do")
        .open(true)
        .header(false)
        .width(480.0)
        .fit()
        .body_padded(false)
        .click_outside(true)
        .on_close(|s: &mut State| s.close_capture())
        .child(body)
        .build(k, layer);
}

fn hairline(k: &Kit) -> El {
    el().w_full().h(1.0).fill(k.c.border_base)
}

fn add_button(_: &Kit, label: &str) -> IconButton {
    IconButton::new(&glyphs::PLUS)
        .control_size(ControlSize::Small)
        .variant(IconButtonVariant::GhostMuted)
        .label(label)
}

/// The name field for a page not created yet: Return creates it, Escape
/// (or an empty name) drops it.
fn naming_row(n: &crate::Naming, depth: u8, k: &Kit) -> El {
    SidebarRow::new("")
        .icon(&glyphs::FILE_TEXT)
        .depth(depth)
        .height(28.0)
        .renaming(
            &n.edit,
            |s: &mut State| s.naming_edit(),
            |s: &mut State, _| s.finish_naming(),
            |s: &mut State, _| s.cancel_naming(),
        )
        .build(k)
        .key("naming")
}

fn note(message: &str, k: &Kit) -> El {
    text(message.to_owned())
        .font(k.ty.small)
        .color(k.c.text_faint)
        .wrap()
        .px(10.0)
        .py(4.0)
}

fn main(s: &State, k: &Kit, caret: Option<(usize, f32, f32)>) -> El {
    let grip = caret.or(s.grip_held);
    let bar = bar_line(s, caret);
    let c = &k.c;
    let body = match &s.page {
        None => centered("Choose a page.", k),
        Some(Load::Loading) => centered("Loading…", k),
        Some(Load::Failed(error)) => centered(error, k),
        Some(Load::Ready(page)) => {
            let mut meta = page.path.clone();
            if let Some(by) = &page.updated_by {
                meta.push_str(&format!(" · updated by {by}"));
            }
            meta.push_str(&format!(
                " · {}",
                page.updated_at.get(..10).unwrap_or(&page.updated_at)
            ));
            if !page.tags.is_empty() {
                meta.push_str(&format!(" · {}", page.tags.join(", ")));
            }
            if s.saving > 0 {
                meta.push_str(" · saving…");
            }
            let editable = s.can_edit();
            let mut head = row().w_full().gap(8.0).center_y().pb(8.0).child(
                text(meta)
                    .key("meta")
                    .font(k.ty.small)
                    .color(c.text_faint)
                    .wrap()
                    .px(8.0)
                    .grow(1.0)
                    .min_w(0.0),
            );
            if editable {
                head = head.child(convert_button(page, k));
            }
            let mut column = col().w_full().max_w(736.0).gap(4.0).child(head);
            if !titled_by_heading(page) {
                column = column.child(title_view(s, editable, k));
            }
            if let Some(notice) = &s.notice {
                column = column.child(
                    text(notice.clone())
                        .key("notice")
                        .font(k.ty.small)
                        .color(c.text_base)
                        .wrap()
                        .selectable(true)
                        .w_full()
                        .padding(10.0)
                        .radius(8.0)
                        .fill(c.layer_02),
                );
            }
            if let Some(refused) = &s.convert_refused {
                column = column.child(
                    col()
                        .key("convert-refused")
                        .w_full()
                        .gap(8.0)
                        .padding(10.0)
                        .radius(8.0)
                        .fill(c.layer_02)
                        .child(
                            // The server's last sentence is for agents; the buttons say it here.
                            text(
                                refused
                                    .split(" Convert with force")
                                    .next()
                                    .unwrap_or(refused)
                                    .to_owned(),
                            )
                            .font(k.ty.small)
                            .color(c.text_base)
                            .wrap(),
                        )
                        .child(
                            row()
                                .gap(6.0)
                                .child(
                                    Button::new("Make simple anyway")
                                        .control_size(ControlSize::Small)
                                        .variant(ButtonVariant::Contrast)
                                        .on_press(|s: &mut State| s.convert("simple", true))
                                        .build(k)
                                        .key("convert-anyway"),
                                )
                                .child(
                                    Button::new("Keep it rich")
                                        .control_size(ControlSize::Small)
                                        .variant(ButtonVariant::Ghost)
                                        .on_press(|s: &mut State| s.convert_refused = None)
                                        .build(k)
                                        .key("convert-cancel"),
                                ),
                        ),
                );
            }
            for (i, segment) in s.segments.iter().enumerate() {
                let content = match segment {
                    Segment::Run(run) => run_view(run, editable, s, k, bar),
                    Segment::Table(t) => table_view(t, editable, s, k),
                    Segment::Object(block) if block.kind() == "image" => {
                        image_view(block, editable, s, k)
                    }
                    Segment::Object(block) => match &s.editing {
                        Some(e) if e.id == block.id => editor(e, k),
                        _ if block.kind().is_empty() || block.kind() == "markdown" => {
                            block_view(&block.id, &block.text, editable, s, k)
                        }
                        // Code with a language edits as its Markdown source.
                        _ if block.kind() == "code" => {
                            block_view(&block.id, &crate::object_source(block), editable, s, k)
                        }
                        _ => note(
                            &format!("A {} block this app can't show yet.", block.kind()),
                            k,
                        ),
                    },
                };
                column = column.child(if editable {
                    reorderable(i, segment, content, s, grip, k)
                } else {
                    content
                });
                if let Some(due) = s.table_due.as_ref().filter(|d| d.after == i) {
                    column = column.child(table_due_view(due, k));
                }
            }
            if !s.uploads.is_empty() {
                column = column.child(
                    text(format!("Uploading {}…", s.uploads.join(", ")))
                        .key("uploading")
                        .font(k.ty.small)
                        .color(c.text_muted)
                        .wrap()
                        .w_full()
                        .padding(10.0)
                        .radius(8.0)
                        .border(1.0, c.border_base),
                );
            }
            let page = col()
                .key("page")
                .w_full()
                .padding(20.0)
                .items_center()
                .child(column);
            if editable {
                // Images dropped anywhere on the page go in after the caret's block.
                page.on_drop_files(|s: &mut State, files, _| {
                    s.upload(files.iter().cloned().map(crate::Source::File).collect())
                })
            } else {
                page
            }
        }
    };
    let mut main = col().key("main").w_full().h_full().min_h(0.0).child(
        col()
            .key("scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec::default())
            .child(body),
    );
    // Formatting floats over the selection's line, out of the page's flow.
    if let Some((_, y, h)) = bar {
        let tools = match &s.link {
            Some(link) => link_field(s, link, k),
            None => format_bar(s, k, (y, h)),
        };
        main = main.child(
            row()
                .key("format-float")
                .padding(4.0)
                .radius(8.0)
                // The `/` menu's surface, which is opaque.
                .fill(k.c.layer_01)
                .border(1.0, k.c.border_base)
                .shadow(4.0, 12.0, Color::BLACK.alpha(0.35))
                .child(tools)
                .anchored("selection-line", rune::Side::Top, rune::Align::Start, 6.0)
                .raise(),
        );
    }
    main
}

/// The line the formatting bar floats over: the active run's, while text
/// is selected in it or the link field is open.
fn bar_line(s: &State, caret: Option<(usize, f32, f32)>) -> Option<(usize, f32, f32)> {
    let run = s.active_run().filter(|_| s.can_edit())?;
    if s.link.is_some() {
        return s.link_at.map(|(y, h)| (run.key, y, h));
    }
    let selected = run.edit.focused && run.edit.anchor != run.edit.focus;
    caret.filter(|c| selected && c.0 == run.key)
}

/// Whether the page starts with its title as a heading, which then is the
/// title: editing it renames the page.
fn titled_by_heading(page: &crate::api::Page) -> bool {
    page.blocks.first().is_some_and(|b| {
        if page.is_rich() {
            b.kind() == "heading"
                && b.rest.get("level").and_then(|l| l.as_u64()) == Some(1)
                && b.text.trim() == page.title.trim()
        } else {
            b.text.strip_prefix("# ").map(str::trim) == Some(page.title.trim())
        }
    })
}

/// The page's title, as big as a heading; editors rename the page by
/// editing it (Return or leaving saves).
fn title_view(s: &State, editable: bool, k: &Kit) -> El {
    let style = TextStyle {
        size: 21.0,
        weight: 700.0,
        line_height: 28.0,
        ..body(k)
    };
    let field = rune::text_input(&s.title, style)
        .key("title")
        .label("Page title")
        .color(k.c.text_base)
        .caret(k.c.text_base, k.selection())
        .placeholder("Untitled", k.c.text_faint)
        .read_only(!editable)
        .single_line()
        .on_edit(|s: &mut State| &mut s.title)
        .on_submit(|s: &mut State, tx: &mut Tx| {
            s.rename();
            if let Some(Segment::Run(run)) = s.segments.first() {
                tx.focus(format!("run/{}", run.key), false);
            }
        })
        .on_focus_lost(|s: &mut State, _| s.rename())
        .w_full();
    // Lined up with the text below, which sits past the grips' gutter.
    let left = if editable { GUTTER + 8.0 } else { 8.0 };
    col()
        .key("titlebox")
        .w_full()
        .pl(left)
        .pr(8.0)
        .pt(4.0)
        .pb(8.0)
        .child(field)
}

/// Formatting for the run last focused, Markdown's worth of it, and
/// Insert image. Its buttons leave the editor focused.
fn format_bar(s: &State, k: &Kit, line: (f32, f32)) -> El {
    let edit = s.active_run().map(|r| &r.edit);
    let mark = |m: Mark| edit.is_some_and(|e| e.has_mark(&m));
    let block = edit.map(|e| e.current_block());
    let is = |b: Block| block == Some(b);
    let mut bar = row()
        .key("format")
        .gap(2.0)
        .center_y()
        .preserve_focus_on_press(true);
    let marks: [(&str, &str, Mark); 4] = [
        ("bold", "B", Mark::Bold),
        ("italic", "I", Mark::Italic),
        ("strike", "S", Mark::Strike),
        ("code", "<>", Mark::Code),
    ];
    for (key, label, m) in marks {
        let on = mark(m.clone());
        bar = bar.child(format_button(k, key, label, on, move |e| {
            e.toggle_mark(m.clone())
        }));
    }
    if s.active_run().is_some_and(|r| r.rich) {
        bar = bar.child(format_button(
            k,
            "underline",
            "U",
            mark(Mark::Underline),
            |e| e.toggle_mark(Mark::Underline),
        ));
        let active = edit.and_then(|e| e.active_color().map(str::to_string));
        for (key, code) in [
            ("red", "#e05252"),
            ("green", "#3fb950"),
            ("blue", "#3b82f6"),
        ] {
            let on = active.as_deref() == Some(code);
            let swatch = el()
                .size(10.0, 10.0)
                .radius(2.0)
                .fill(rune::color::hex(code).unwrap_or(k.c.text_base));
            bar = bar.child(
                row()
                    .key(format!("fmt/{key}"))
                    .role("button")
                    .label(format!("{key} text"))
                    .center()
                    .size(24.0, 24.0)
                    .radius(k.radius.sm)
                    .fill(if on { k.c.layer_03 } else { k.c.layer_01 })
                    .child(swatch)
                    .on_press(move |s: &mut State, tx: &mut Tx| {
                        s.format(tx, &move |e| {
                            e.set_color(if on { None } else { Some(code) })
                        })
                    }),
            );
        }
    }
    let linked = edit
        .and_then(|e| e.active_link())
        .and_then(crate::outline::own_link)
        .is_some();
    bar = bar
        .child(
            bar_button(k, "link", "Link", linked)
                .on_press(move |s: &mut State, tx: &mut Tx| {
                    s.link_at = Some(line);
                    s.toggle_link(tx)
                })
                .build(k)
                .key("fmt/link")
                .focusable(false),
        )
        .child(el().w(8.0));
    let blocks: [(&str, &str, Block); 7] = [
        ("h1", "H1", Block::Heading(1)),
        ("h2", "H2", Block::Heading(2)),
        ("h3", "H3", Block::Heading(3)),
        ("bullet", "• List", Block::Bullet(0)),
        ("numbered", "1. List", Block::Numbered(0)),
        ("quote", "Quote", Block::Quote),
        ("codeblock", "Code", Block::Code),
    ];
    for (key, label, b) in blocks {
        let on = match b {
            Block::Bullet(_) => matches!(block, Some(Block::Bullet(_))),
            Block::Numbered(_) => matches!(block, Some(Block::Numbered(_))),
            b => is(b),
        };
        bar = bar.child(format_button(k, key, label, on, move |e| e.toggle_block(b)));
    }
    bar.child(format_button(k, "rule", "—", false, |e| e.insert_rule()))
}

fn bar_button(_: &Kit, _key: &str, label: &str, active: bool) -> Button {
    Button::new(label)
        .control_size(ControlSize::Small)
        .variant(if active {
            ButtonVariant::Contrast
        } else {
            ButtonVariant::Ghost
        })
}

fn format_button(
    k: &Kit,
    key: &str,
    label: &str,
    active: bool,
    change: impl Fn(&mut TextEdit) + 'static,
) -> El {
    bar_button(k, key, label, active)
        .on_press(move |s: &mut State, tx: &mut Tx| s.format(tx, &change))
        .build(k)
        .key(format!("fmt/{key}"))
        .focusable(false)
}

/// Where a link on the selection goes: an address, or a page by its name.
/// Return applies it; Escape cancels.
fn link_field(s: &State, link: &TextEdit, k: &Kit) -> El {
    let field = TextInput::new(link)
        .label("Link to")
        .placeholder("Address or page name")
        .on_edit(|s: &mut State| match &mut s.link {
            Some(link) => link,
            None => &mut s.scratch,
        })
        .on_submit(|s: &mut State, tx: &mut Tx| s.apply_link(tx))
        .on_key(|s: &mut State, ev, tx| {
            if matches!(ev.key, Key::Escape) {
                s.link = None;
                if let Some(key) = s.active {
                    tx.focus(format!("run/{key}"), false);
                }
                return true;
            }
            false
        })
        .build(k)
        .key("link-url")
        .w(320.0);
    let mut column = col().gap(2.0).child(field);
    for (i, page) in s.link_pages().into_iter().enumerate() {
        let url = format!("notes:{}", page.id);
        column = column.child(
            row()
                .key(format!("link-page/{i}"))
                .role("button")
                .label(page.title.clone())
                .w(320.0)
                .h(MENU_ROW)
                .px(8.0)
                .radius(4.0)
                .center_y()
                // Return picks the first.
                .fill(if i == 0 {
                    k.c.layer_03
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(k.c.layer_02)
                .child(
                    text(page.title.clone())
                        .font(k.ty.ui)
                        .color(k.c.text_base)
                        .truncate(),
                )
                .on_press(move |s: &mut State, tx: &mut Tx| s.link_to(&url, tx)),
        );
    }
    column
}

/// A run of text blocks in one rich editor; read-only for viewers. It's
/// rune-kit's plain `TextArea` built by hand, so the `/` menu can open in a
/// gap under the caret's line (`line_widget`), which needs the field itself.
fn run_view(run: &Run, editable: bool, s: &State, k: &Kit, bar: Option<(usize, f32, f32)>) -> El {
    let key = run.key;
    let c = &k.c;
    let style = body(k);
    let (accent, muted) = (c.text_accent, c.text_muted);
    let mut field = rune::text_input(&run.edit, style)
        .key(format!("run/{key}"))
        .color(c.text_base)
        .rich_style(RichStyle {
            link: c.text_accent,
            code_fg: None,
            code_bg: c.layer_03,
            code_block_bg: c.layer_02,
            quote_bar: c.border_strong,
            marker: Some(c.text_muted),
        })
        .placeholder(
            if editable {
                "Write here, or type / for blocks and [[ to link a page."
            } else {
                ""
            },
            c.text_faint,
        )
        .caret(c.text_base, k.selection())
        .read_only(!editable)
        // Checkboxes read as part of the line; page links as chips.
        .pill_style(move |id| {
            if id.starts_with("todo:") {
                PillStyle::new().bg(Color::TRANSPARENT).fg(muted).pad_x(2.0)
            } else {
                PillStyle::new()
                    .bg(accent.alpha(0.15))
                    .fg(accent)
                    .radius(4.0)
            }
        })
        .on_pill_press(move |s: &mut State, id, _, tx: &mut Tx| s.pill_pressed(key, id, tx.clock()))
        .on_edit(move |s: &mut State| s.run_edit(key))
        .on_input_change(move |s: &mut State, tx: &mut Tx| s.changed(key, tx.clock()))
        .on_submit(move |s: &mut State, tx: &mut Tx| s.new_paragraph(key, tx.clock()))
        .on_focus_change(move |s: &mut State, focused, _| {
            if focused {
                s.active = Some(key);
                s.table_active = None;
                s.grip_held = None;
            }
        })
        .on_focus_lost(move |s: &mut State, _| s.leave(key))
        .on_input_key(move |s: &mut State, ev, tx: &mut Tx| s.run_key(key, ev, tx))
        .on_input_paste(move |s: &mut State, content, tx: &mut Tx| {
            s.paste(content) || s.paste_text(key, content.text(), tx.clock())
        })
        .on_link(|s: &mut State, url, tx| s.open_link(url, tx))
        .w_full();
    let quiet = crate::outline::quiet(&run.edit);
    field = field.text_highlights(
        quiet
            .into_iter()
            .map(|range| TextHighlight::new(range, Color::TRANSPARENT).color(muted)),
    );
    if let Some((at, rows, menu)) = menu_view(s, key, k) {
        field = field.line_widget(at, rows as f32 * MENU_ROW + 14.0, menu);
    }
    // A click in a gap puts the caret at the end of the block above it.
    for (at, gap) in block_gaps(&run.edit) {
        let spacer = el()
            .w_full()
            .h(gap)
            .on_press(move |s: &mut State, tx: &mut Tx| {
                s.run_edit(key).set_caret(at);
                tx.focus(format!("run/{key}"), false);
            });
        field = field.line_widget(at, gap, spacer);
    }
    let mut boxed = col()
        .key(format!("runbox/{key}"))
        .role("textbox")
        .w_full()
        .padding(8.0)
        .child(rune::auto_grow(field, 1, 100_000));
    // What the floating formatting bar anchors to.
    if let Some((_, y, h)) = bar.filter(|b| b.0 == key) {
        boxed = boxed.child(el().key("selection-line").size(1.0, h).absolute(8.0, y));
    }
    boxed
}

const MENU_ROW: f32 = 28.0;

/// Body text on the page: rune-kit Markdown's reading size and line, so
/// text being edited and blocks drawn as Markdown share one rhythm.
fn body(k: &Kit) -> TextStyle {
    TextStyle {
        line_height: 22.0,
        ..k.ty.body
    }
}

/// How a line spaces from its neighbours: the space above and below it.
fn margins(edit: &TextEdit, line: usize, start: usize) -> [f32; 2] {
    let todo = crate::doc::todo_line(edit, start).is_some();
    match edit.blocks().get(line).copied().unwrap_or(Block::Paragraph) {
        Block::Heading(1) => [28.0, 12.0],
        Block::Heading(2) => [24.0, 10.0],
        Block::Heading(_) => [20.0, 8.0],
        Block::Bullet(_) | Block::Numbered(_) => [8.0, 12.0],
        Block::Paragraph if todo => [8.0, 12.0],
        Block::Quote => [16.0, 16.0],
        Block::Code | Block::Rule => [12.0, 12.0],
        Block::Paragraph => [0.0, 12.0],
    }
}

/// The space between a run's blocks, as rune-kit Markdown spaces them
/// (`MarkdownStyle::from_kit`): each gap is the larger of the margins either
/// side, as CSS collapses them, and list items sit 4 apart. The editor has no
/// block spacing, so each gap is an empty line widget under a block's last
/// line: display-only, leaving the text, caret and undo alone.
fn block_gaps(edit: &TextEdit) -> Vec<(usize, f32)> {
    let mut lines = Vec::new();
    let mut start = 0;
    for line in edit.text.split('\n') {
        lines.push(start..start + line.len());
        start += line.len() + 1;
    }
    let list = |i: usize, start: usize| {
        matches!(
            edit.blocks().get(i),
            Some(Block::Bullet(_) | Block::Numbered(_))
        ) || crate::doc::todo_line(edit, start).is_some()
    };
    let mut gaps = Vec::new();
    for (i, pair) in lines.windows(2).enumerate() {
        let (this, next) = (&pair[0], &pair[1]);
        let same =
            |b: Block| edit.blocks().get(i) == Some(&b) && edit.blocks().get(i + 1) == Some(&b);
        // A soft break continues the block; a code block's lines are one block.
        if edit.soft_breaks().contains(&(i as u32 + 1)) || same(Block::Code) {
            continue;
        }
        let gap = if list(i, this.start) && list(i + 1, next.start) {
            4.0
        } else {
            margins(edit, i, this.start)[1].max(margins(edit, i + 1, next.start)[0])
        };
        gaps.push((this.end, gap));
    }
    gaps
}
const GUTTER: f32 = 20.0;

/// A segment with a grip in its gutter that drags it (an object or table)
/// or the caret's block (a focused run), and a drop target that moves a
/// dragged block above or below it, or after a run's block under the pointer.
fn reorderable(
    i: usize,
    segment: &Segment,
    content: El,
    s: &State,
    grip: Option<(usize, f32, f32)>,
    k: &Kit,
) -> El {
    let c = &k.c;
    let handle = |label: String| {
        text("⠿")
            .font(k.ty.ui)
            .color(c.text_muted)
            .drag_preview_label(label)
            .on_payload_drag_end(|s: &mut State, _, _| {
                s.drop_hint = None;
                s.grip_held = None;
            })
    };
    let mut gutter = col().w(GUTTER).h_full().items_center();
    match segment {
        Segment::Run(run) => {
            let bases = s.grip_blocks(run.key);
            if let (Some((key, y, h)), Some(base)) = (grip, bases.first())
                && key == run.key
            {
                let label: String = match bases.len() {
                    1 => base.text.chars().take(40).collect(),
                    n => format!("{n} blocks"),
                };
                gutter = gutter.child(
                    handle(label)
                        .key(format!("grip/{}", base.id))
                        .draggable(move |s: &State| {
                            let ids: Vec<String> =
                                s.grip_blocks(key).iter().map(|b| b.id.clone()).collect();
                            (!ids.is_empty()).then(|| DragPayload::new(Moving(ids)))
                        })
                        .on_pointer_move_local(move |s: &mut State, _, _| {
                            s.grip_held = Some((key, y, h))
                        })
                        // A click without a drag gives the run its focus back.
                        .on_press(move |s: &mut State, tx: &mut Tx| {
                            s.grip_held = None;
                            tx.focus(format!("run/{key}"), false);
                        })
                        .absolute(4.0, y + (h - 18.0).max(0.0) / 2.0),
                );
            }
        }
        _ => {
            let id = segment.first_id().unwrap_or("").to_string();
            let label = match segment {
                Segment::Table(_) => "Table".to_string(),
                Segment::Object(b) if b.kind() == "image" => "Image".to_string(),
                _ => "Block".to_string(),
            };
            gutter = gutter.child(
                handle(label)
                    .key(format!("grip/{id}"))
                    .drag_payload(Moving(vec![id]))
                    .pt(6.0),
            );
        }
    }
    let run_key = match segment {
        Segment::Run(run) => Some(run.key),
        _ => None,
    };
    let line = |on: bool| {
        el().w_full().h(2.0).radius(1.0).fill(if on {
            c.text_accent
        } else {
            Color::TRANSPARENT
        })
    };
    let hint = s.drop_hint.filter(|(at, _)| *at == i);
    col()
        .key(format!("segment/{i}"))
        .w_full()
        .child(line(hint == Some((i, false))))
        .child(
            row()
                .w_full()
                .child(gutter)
                .child(col().grow(1.0).min_w(0.0).child(content)),
        )
        .child(line(hint == Some((i, true)) && run_key.is_none()))
        .on_payload_hover(move |s: &mut State, hover, _| {
            s.drop_hint = match (hover.phase(), hover.point()) {
                (PayloadHoverPhase::Leave, _) | (_, None) => None,
                // In a run, the block under the pointer decides; only its top edge shows.
                (_, Some(p)) if run_key.is_some() => Some((i, p.y > 12.0)),
                (_, Some(p)) => Some((i, below(&p))),
            };
        })
        .on_payload_drop_as(
            move |s: &mut State, m: &Moving, p: PointerEvent, tx: &mut Tx| {
                let block = m.0.clone();
                match run_key {
                    Some(key) if p.y > 12.0 => {
                        tx.text_offset_at(
                            format!("run/{key}"),
                            p.window_x,
                            p.window_y,
                            move |s: &mut State, at, _| s.dropped(&block, i, true, at),
                        );
                    }
                    Some(_) => s.dropped(&block, i, false, None),
                    None => s.dropped(&block, i, below(&p), None),
                }
            },
        )
}

fn below(p: &PointerEvent) -> bool {
    p.y > p.h / 2.0
}

/// The table `/table` asked for, until the server has added it: an empty
/// 2×2 grid whose first cell takes typing, in the table's own look.
fn table_due_view(due: &crate::TableDue, k: &Kit) -> El {
    let c = &k.c;
    let header = TextStyle {
        weight: 600.0,
        ..body(k)
    };
    let field = rune::text_input(&due.first, header)
        .key("table-due")
        .label("Row 1, column 1")
        .color(c.text_base)
        .caret(c.text_base, k.selection())
        .placeholder("Heading", c.text_faint)
        .single_line()
        .on_edit(|s: &mut State| match &mut s.table_due {
            Some(due) => &mut due.first,
            None => &mut s.scratch,
        })
        .w_full();
    let cell = |child: El, left: bool| {
        let mut cell = col().w_frac(0.5).min_w(0.0).px(8.0).py(5.0).child(child);
        if left {
            cell = cell.border_sides([0.0, 0.0, 0.0, 1.0], c.border_base);
        }
        cell
    };
    let blank = || el().h(body(k).line_height);
    let grid = col()
        .w_full()
        .radius(6.0)
        .border(1.0, c.border_base)
        .clip_rounded(6.0)
        .child(
            row()
                .w_full()
                .fill(c.layer_01)
                .child(cell(field, false))
                .child(cell(blank(), true)),
        )
        .child(
            row()
                .w_full()
                .border_sides([1.0, 0.0, 0.0, 0.0], c.border_base)
                .child(cell(blank(), false))
                .child(cell(blank(), true)),
        );
    // Lined up with segments past the grips' gutter.
    row()
        .key("table-due-box")
        .w_full()
        .child(el().w(GUTTER))
        .child(col().grow(1.0).min_w(0.0).px(8.0).py(4.0).child(grid))
}

/// A rich table as a grid of one-line cell editors (the first row the
/// header), with row and column controls once a cell has been focused.
fn table_view(t: &Table, editable: bool, s: &State, k: &Kit) -> El {
    let c = &k.c;
    let id = t.id().to_string();
    let mut grid = col()
        .key(format!("table/{id}"))
        .w_full()
        .radius(6.0)
        .border(1.0, c.border_base)
        .clip_rounded(6.0);
    {
        let id = id.clone();
        grid = grid.on_layout(move |s: &mut State, r| {
            if let Some(t) = s.table_mut(&id) {
                t.px = r[2];
            }
        });
    }
    for (r, cells) in t.cells.iter().enumerate() {
        let mut line = row().w_full();
        if r > 0 {
            line = line.border_sides([1.0, 0.0, 0.0, 0.0], c.border_base);
        }
        if r == 0 {
            line = line.fill(c.layer_01);
        }
        for (ci, edit) in cells.iter().enumerate() {
            let style = if r == 0 {
                TextStyle {
                    weight: 600.0,
                    ..body(k)
                }
            } else {
                body(k)
            };
            let (a, b, d, e) = (id.clone(), id.clone(), id.clone(), id.clone());
            let mut field = rune::text_input(edit, style)
                .key(format!("cell/{id}/{r}/{ci}"))
                .label(format!("Row {}, column {}", r + 1, ci + 1))
                .color(c.text_base)
                .caret(c.text_base, k.selection())
                .read_only(!editable)
                .rich_style(RichStyle {
                    link: c.text_accent,
                    code_fg: None,
                    code_bg: c.layer_03,
                    code_block_bg: c.layer_02,
                    quote_bar: c.border_strong,
                    marker: Some(c.text_muted),
                })
                .on_edit(move |s: &mut State| s.cell_edit(&a, r, ci))
                .on_input_change(move |s: &mut State, tx: &mut Tx| s.table_changed(&b, tx.clock()))
                .on_submit(move |s: &mut State, _: &mut Tx| s.cell_submit(&d, r, ci))
                .on_link(|s: &mut State, url, tx| s.open_link(url, tx))
                .on_focus_change(move |s: &mut State, focused, _| {
                    if focused {
                        s.table_focus(&e, r, ci);
                        s.grip_held = None;
                    }
                })
                .w_full();
            if r == 0 && editable {
                field = field.placeholder("Heading", c.text_faint);
            }
            // An aligned column's field is as wide as its text, so it can sit
            // to the right or centre.
            let aligned = matches!(t.align(ci), Some("center" | "right"));
            if aligned {
                field = field.w_fit().min_w(16.0);
            }
            let mut cell = col().w_frac(t.col_width(ci)).min_w(0.0).px(8.0).py(5.0);
            if ci > 0 {
                cell = cell.border_sides([0.0, 0.0, 0.0, 1.0], c.border_base);
            }
            // Alignment shows as where the text sits.
            cell = match t.align(ci) {
                Some("center") => cell.items_center(),
                Some("right") => cell.items_end(),
                _ => cell,
            };
            line = line.child(cell.child(field));
        }
        grid = grid.child(line);
    }
    // A handle on each border between columns: drag to resize the pair,
    // double-click to make every column as wide.
    if editable && t.px > 0.0 {
        let mut x = 0.0;
        for ci in 0..t.width().saturating_sub(1) {
            x += t.col_width(ci) * t.px;
            let (a, b) = (id.clone(), id.clone());
            let line = if t.resizing.is_some() {
                c.border_strong
            } else {
                Color::TRANSPARENT
            };
            grid = grid.child(
                row()
                    .key(format!("col-border/{id}/{ci}"))
                    .pin(Some(x - 4.0), Some(0.0), None, Some(0.0))
                    .w(8.0)
                    .justify_center()
                    .cursor(Cursor::ResizeColumn)
                    .label(format!("Resize column {}", ci + 1))
                    .on_drag(move |s: &mut State, d: &mut Drag, tx: &mut Tx| {
                        tx.instant();
                        s.table_resize(&a, ci, d, tx.clock());
                    })
                    .on_double_press(move |s: &mut State, tx: &mut Tx| {
                        s.table_equal_widths(&b, tx.clock())
                    })
                    .child(el().w(2.0).h_full().fill(line)),
            );
        }
    }
    let mut el = col()
        .key(format!("block/{id}"))
        .w_full()
        .px(8.0)
        .py(4.0)
        .gap(4.0)
        .child(grid);
    if editable && s.table_active.as_deref() == Some(id.as_str()) {
        // They wrap on a narrow page; alignment, for the focused column, sits
        // apart from the row and column buttons.
        let mut controls = row()
            .key(format!("table-controls/{id}"))
            .w_full()
            .flex_wrap()
            .gap(2.0);
        let mut aligns = row().key(format!("table-align/{id}")).pl(12.0).gap(2.0);
        for (label, op) in [
            ("Row above", TableOp::RowAbove),
            ("Row below", TableOp::RowBelow),
            ("Column left", TableOp::ColLeft),
            ("Column right", TableOp::ColRight),
            ("Delete row", TableOp::RemoveRow),
            ("Delete column", TableOp::RemoveCol),
            ("Delete table", TableOp::Remove),
            ("Left", TableOp::Align("left")),
            ("Centre", TableOp::Align("center")),
            ("Right", TableOp::Align("right")),
        ] {
            let id = id.clone();
            let key = format!("table-{}/{id}", label.to_lowercase().replace(' ', "-"));
            // Alignment buttons show the focused column's, as the image
            // size buttons show its size.
            let button = match op {
                TableOp::Align(a) => {
                    let col = t.focus.map_or(0, |(_, col)| col);
                    bar_button(k, label, label, t.align(col) == Some(a))
                }
                _ => Button::new(label)
                    .control_size(ControlSize::Small)
                    .variant(ButtonVariant::GhostMuted),
            };
            let button = button
                .on_press(move |s: &mut State| s.table_op(&id, op))
                .build(k)
                .key(key)
                .focusable(false);
            if matches!(op, TableOp::Align(_)) {
                aligns = aligns.child(button);
            } else {
                controls = controls.child(button);
            }
        }
        el = el.child(controls.child(aligns));
    }
    el
}

/// The `/` menu or `[[` page picker open in run `key`: the byte it opens
/// under, its rows, and the menu.
fn menu_view(s: &State, key: usize, k: &Kit) -> Option<(usize, usize, El)> {
    let (run, query) = s.menu()?;
    if run != key {
        return None;
    }
    let c = &k.c;
    let labels: Vec<String> = match query.trigger {
        Trigger::Blocks => s
            .menu_items(&query)
            .iter()
            .map(|i| i.label.to_string())
            .collect(),
        Trigger::Pages => s
            .menu_pages(&query)
            .iter()
            .map(|p| p.title.clone())
            .collect(),
    };
    let empty = match query.trigger {
        Trigger::Blocks => "No block matches",
        Trigger::Pages => "No page matches",
    };
    let rows = labels.len().max(1);
    let sel = s.menu_sel.min(rows - 1);
    let mut list = col()
        .key("menu")
        .w(280.0)
        .padding(4.0)
        .radius(8.0)
        .fill(c.layer_01)
        .border(1.0, c.border_base);
    if labels.is_empty() {
        list = list.child(
            row()
                .h(MENU_ROW)
                .px(8.0)
                .center_y()
                .child(text(empty).font(k.ty.small).color(c.text_faint)),
        );
    }
    for (i, label) in labels.into_iter().enumerate() {
        list = list.child(
            row()
                .key(format!("menu/{i}"))
                .role("menuitem")
                .label(label.clone())
                .h(MENU_ROW)
                .px(8.0)
                .radius(4.0)
                .center_y()
                .fill(if i == sel {
                    c.layer_03
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(c.layer_02)
                .child(text(label).font(k.ty.ui).color(c.text_base).truncate())
                .on_press(move |s: &mut State, tx: &mut Tx| s.menu_choose(i, tx)),
        );
    }
    Some((query.range.end, rows, row().w_full().pt(4.0).child(list)))
}

/// A block the rich editor can't show, as Markdown with its images; for an
/// editor, clicking it opens its source.
fn block_view(id: &str, source: &str, editable: bool, s: &State, k: &Kit) -> El {
    let images = s.images.clone();
    let el = col()
        .key(format!("block/{id}"))
        .w_full()
        .px(8.0)
        .py(4.0)
        .radius(6.0)
        .child(
            Markdown::new(source.to_owned())
                .selectable(!editable)
                .images(move |src| images.get(src).cloned())
                .build(k),
        );
    if !editable {
        return el;
    }
    let id = id.to_owned();
    el.hover_fill(k.c.layer_01)
        .on_press(move |s: &mut State, tx: &mut Tx| {
            s.start_edit(&id);
            tx.focus("editor", false);
        })
}

/// A rich image block: the picture at its width, its caption, and for an
/// editor, size and remove buttons.
fn image_view(block: &crate::api::Block, editable: bool, s: &State, k: &Kit) -> El {
    let att = block
        .rest
        .get("attachment")
        .and_then(|a| a.as_str())
        .unwrap_or("");
    let caption = block
        .rest
        .get("caption")
        .and_then(|c| c.as_str())
        .unwrap_or("");
    let width = block.rest.get("width").and_then(|w| w.as_f64());
    let images = s.images.clone();
    let picture = Markdown::new(format!("![{caption}](att:{att})"))
        .images(move |src| images.get(src).cloned())
        .build(k);
    let mut el = col()
        .key(format!("block/{}", block.id))
        .w_full()
        .px(8.0)
        .py(4.0)
        .gap(4.0)
        .child(
            col()
                .w_full()
                .max_w(720.0 * width.unwrap_or(1.0) as f32)
                .child(picture),
        );
    if !caption.is_empty() {
        el = el.child(
            text(caption.to_owned())
                .font(k.ty.small)
                .color(k.c.text_muted)
                .wrap(),
        );
    }
    if !editable {
        return el;
    }
    let mut controls = row().key(format!("image-controls/{}", block.id)).gap(2.0);
    let content = crate::doc::content(block);
    for (label, w) in [("Small", Some(0.33)), ("Medium", Some(0.6)), ("Full", None)] {
        let mut value = content.clone();
        match w {
            Some(w) => value["width"] = w.into(),
            None => {
                value.as_object_mut().map(|m| m.remove("width"));
            }
        }
        let id = block.id.clone();
        controls = controls.child(
            bar_button(k, label, label, width == w)
                .on_press(move |s: &mut State| s.change_object(&id, Some(value.clone())))
                .build(k)
                .key(format!("image-{}/{}", label.to_lowercase(), block.id)),
        );
    }
    let id = block.id.clone();
    el.child(
        controls.child(
            Button::new("Remove")
                .control_size(ControlSize::Small)
                .variant(ButtonVariant::GhostMuted)
                .on_press(move |s: &mut State| s.change_object(&id, None))
                .build(k)
                .key(format!("image-remove/{}", block.id)),
        ),
    )
}

/// An object's Markdown source. Leaving it saves; Escape discards.
fn editor(e: &Editing, k: &Kit) -> El {
    let id = e.id.clone();
    TextArea::new(&e.edit)
        .label("Block source")
        .placeholder("Markdown. A blank line starts another block.")
        .auto_grow(1, 40)
        .width(None)
        .on_edit(|s: &mut State| match &mut s.editing {
            Some(e) => &mut e.edit,
            None => &mut s.scratch,
        })
        .on_blur(move |s: &mut State, _| s.finish_if(&id))
        .on_key(|s: &mut State, ev, _| {
            if matches!(ev.key, Key::Escape) {
                s.cancel_edit();
                return true;
            }
            if ev.is_command('s') {
                s.save_now();
                return true;
            }
            false
        })
        .build(k)
        .key("editor")
        .w_full()
}

fn centered(message: &str, k: &Kit) -> El {
    col().w_full().padding(48.0).center().child(
        text(message.to_owned())
            .font(k.ty.ui)
            .color(k.c.text_muted)
            .wrap(),
    )
}

//! The window: a sign-in screen, then a sidebar of Spaces and their page
//! trees beside the page shown: rich editors for its text, with a
//! formatting bar, and objects (images, tables…) rendered as Markdown.

use rune::{
    Block, Color, Cx, El, Key, Mark, PillStyle, RichStyle, ScrollSpec, TextEdit, TextStyle, Tx,
    col, el, row, text,
};
use rune_kit::shell::{SidebarRow, SidebarSection, SplitView, Toolbar};
use rune_kit::{Button, ButtonVariant, ControlSize, Kit, Markdown, TextArea, TextInput, glyphs};

use crate::slash::Trigger;
use crate::{Editing, Load, Phase, Run, Segment, State};

pub fn view(s: &State, cx: &mut Cx<State>) -> El {
    let k = Kit::neutral(cx.system_dark());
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
        .child(text("Notes").font(k.ty.body_medium).color(c.text_base))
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
        .fill(c.bg_base)
        .child(card)
}

fn signed_in(s: &State, cx: &mut Cx<State>, k: &Kit) -> El {
    let title = match &s.page {
        Some(Load::Ready(page)) => page.title.clone(),
        _ => String::new(),
    };
    let convert = match &s.page {
        Some(Load::Ready(page)) if s.can_edit() => {
            let (label, to) = if page.is_rich() {
                ("Make simple", "simple")
            } else {
                ("Make rich", "rich")
            };
            Some(
                Button::new(label)
                    .variant(ButtonVariant::GhostMuted)
                    .on_press(move |s: &mut State| s.convert(to, false))
                    .build(k)
                    .key("convert"),
            )
        }
        _ => None,
    };
    let mut actions = row().gap(4.0);
    if let Some(convert) = convert {
        actions = actions.child(convert);
    }
    // Leading, not the centred title: the centre spans the whole bar, so a
    // long title would run under the buttons, while leading gives way first.
    let toolbar = Toolbar::new()
        .leading(
            text(title)
                .key("title")
                .font(k.ty.ui_medium)
                .color(k.c.text_base)
                .truncate()
                .shrink()
                .min_w(0.0),
        )
        .trailing(
            actions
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
                        .on_press(|s: &mut State| s.reload())
                        .build(k)
                        .key("reload"),
                )
                .child(
                    Button::new("Sign out")
                        .variant(ButtonVariant::GhostMuted)
                        .on_press(|s: &mut State| s.sign_out(None))
                        .build(k)
                        .key("sign-out"),
                ),
        );
    SplitView::new(main(s, k))
        .sidebar(&s.sidebar, |s: &mut State| &mut s.sidebar, sidebar(s, k))
        .toolbar(toolbar)
        .titlebar_inset(cx.titlebar_inset())
        .frame_inset(8.0)
        .toolbar_in_panel()
        .reduced_motion(cx.is_reduced_motion())
        .build(k)
}

fn sidebar(s: &State, k: &Kit) -> El {
    let c = &k.c;
    let mut list = rune_kit::shell::Sidebar::new()
        .label("Spaces")
        .inset(0.0)
        .row_gap(2.0);
    if let Some(me) = &s.me {
        list = list.footer(
            SidebarRow::new(me.email.clone())
                .height(28.0)
                .select_only()
                .build(k)
                .key("me"),
        );
    }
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
        let mut section = SidebarSection::new(name)
            .key(format!("space/{}", space.id))
            .collapsed(collapsed)
            .on_toggle(move |s: &mut State, _| s.toggle_space(&id));
        match s.pages.get(&space.id) {
            Some(Load::Ready(pages)) => {
                section = section.count(pages.len());
                if pages.is_empty() {
                    section = section.row(note("No pages.", k));
                }
                for page in pages {
                    let selected = s
                        .selected
                        .as_ref()
                        .is_some_and(|(sp, pg)| sp == &space.id && pg == &page.id);
                    let (sp, pg) = (space.id.clone(), page.id.clone());
                    // The tree comes from paths: `a/b` sits under `a`.
                    let depth = page.path.matches('/').count().min(6) as u8;
                    section = section.row(
                        SidebarRow::new(page.title.clone())
                            .icon(&glyphs::FILE_TEXT)
                            .depth(depth)
                            .height(28.0)
                            .selected(selected)
                            .on_select(move |s: &mut State, _| s.select(sp.clone(), pg.clone()))
                            .build(k)
                            .key(format!("page/{}/{}", space.id, page.id)),
                    );
                }
            }
            Some(Load::Failed(error)) => section = section.row(note(error, k)),
            _ => section = section.row(note("Loading pages…", k)),
        }
        list = list.section(section);
    }
    let _ = c;
    list.build(k)
}

fn note(message: &str, k: &Kit) -> El {
    text(message.to_owned())
        .font(k.ty.small)
        .color(k.c.text_faint)
        .wrap()
        .px(10.0)
        .py(4.0)
}

fn main(s: &State, k: &Kit) -> El {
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
            let mut column = col().w_full().max_w(736.0).gap(4.0).child(
                text(meta)
                    .key("meta")
                    .font(k.ty.small)
                    .color(c.text_faint)
                    .wrap()
                    .px(8.0)
                    .pb(8.0),
            );
            if editable {
                column = column.child(format_bar(s, k));
                if let Some(link) = &s.link {
                    column = column.child(link_field(link, k));
                }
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
            for segment in &s.segments {
                column = column.child(match segment {
                    Segment::Run(run) => run_view(run, editable, s, k),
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
                });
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
    col().key("main").w_full().h_full().min_h(0.0).child(
        col()
            .key("scroll")
            .w_full()
            .grow(1.0)
            .min_h(0.0)
            .scroll(ScrollSpec::default())
            .child(body),
    )
}

/// Formatting for the run last focused, Markdown's worth of it, and
/// Insert image. Its buttons leave the editor focused.
fn format_bar(s: &State, k: &Kit) -> El {
    let edit = s.active_run().map(|r| &r.edit);
    let mark = |m: Mark| edit.is_some_and(|e| e.has_mark(&m));
    let block = edit.map(|e| e.current_block());
    let is = |b: Block| block == Some(b);
    let mut bar = row()
        .key("format")
        .gap(2.0)
        .center_y()
        .px(4.0)
        .pb(6.0)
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
                    .on_press_tx(move |s: &mut State, tx: &mut Tx| {
                        s.format(tx, &move |e| {
                            e.set_color(if on { None } else { Some(code) })
                        })
                    }),
            );
        }
    }
    let linked = edit.is_some_and(|e| e.active_link().is_some());
    bar = bar
        .child(
            bar_button(k, "link", "Link", linked)
                .on_press_tx(|s: &mut State, tx: &mut Tx| s.toggle_link(tx))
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
        .child(el().grow(1.0))
        .child(
            Button::new("Insert image")
                .control_size(ControlSize::Small)
                .variant(ButtonVariant::GhostMuted)
                .on_press_tx(|_: &mut State, tx: &mut Tx| crate::pick_image(tx))
                .build(k)
                .key("insert-image"),
        )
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
        .on_press_tx(move |s: &mut State, tx: &mut Tx| s.format(tx, &change))
        .build(k)
        .key(format!("fmt/{key}"))
        .focusable(false)
}

/// The URL for a link on the selection. Return applies it; Escape cancels.
fn link_field(link: &TextEdit, k: &Kit) -> El {
    TextInput::new(link)
        .label("Link to")
        .placeholder("https://…")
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
        .w_full()
        .pb(6.0)
}

/// A run of text blocks in one rich editor; read-only for viewers. It's
/// rune-kit's plain `TextArea` built by hand, so the `/` menu can open in a
/// gap under the caret's line (`line_widget`), which needs the field itself.
fn run_view(run: &Run, editable: bool, s: &State, k: &Kit) -> El {
    let key = run.key;
    let c = &k.c;
    let style = TextStyle {
        line_height: (13.0f32 * 1.35 * 2.0).round() / 2.0,
        ..k.ty.ui
    };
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
                PillStyle::new().bg(Color::TRANSPARENT).fg(muted)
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
            }
        })
        .on_focus_lost(move |s: &mut State, _| s.leave(key))
        .on_input_key(move |s: &mut State, ev, tx: &mut Tx| s.run_key(key, ev, tx))
        .on_input_paste(|s: &mut State, content, _| s.paste(content))
        .w_full();
    if let Some((at, rows, menu)) = menu_view(s, key, k) {
        field = field.line_widget(at, rows as f32 * MENU_ROW + 14.0, menu);
    }
    col()
        .key(format!("runbox/{key}"))
        .role("textbox")
        .w_full()
        .padding(8.0)
        .child(rune::auto_grow(field, 1, 100_000))
}

const MENU_ROW: f32 = 28.0;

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
                .on_press_tx(move |s: &mut State, tx: &mut Tx| s.menu_choose(i, tx)),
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
        .on_press_tx(move |s: &mut State, tx: &mut Tx| {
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

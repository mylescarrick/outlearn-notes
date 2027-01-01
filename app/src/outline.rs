//! To-dos in the rich editor as an outline: each with the notes under it,
//! and the to-dos and list items nested under those. Also the web addresses
//! in an editor's text, which show as links.
//!
//! A to-do's notes are the soft lines after its own. They're list lines, which
//! the editor sets in without a marker, as it does a list item's line breaks.

use std::ops::Range;

use rune::{Block, Mark, MarkRange, TextEdit};

use crate::doc::{self, Todo};

/// One editor line.
struct Line {
    start: usize,
    end: usize,
    block: Block,
    /// It continues the line above.
    soft: bool,
    todo: Option<(Todo, Range<usize>)>,
}

impl Line {
    /// How deep a to-do or list item is; `None` for anything else, and for
    /// notes.
    fn level(&self) -> Option<u8> {
        match (&self.todo, self.block) {
            (Some((todo, _)), _) => Some(todo.level),
            (None, Block::Bullet(l) | Block::Numbered(l)) if !self.soft => Some(l),
            _ => None,
        }
    }
}

fn lines(e: &TextEdit) -> Vec<Line> {
    let mut start = 0;
    e.text
        .split('\n')
        .enumerate()
        .map(|(i, text)| {
            let at = start;
            start += text.len() + 1;
            let todo = doc::todo_line(e, at);
            Line {
                start: at,
                end: at + text.len(),
                block: e.blocks().get(i).copied().unwrap_or_default(),
                soft: todo.is_none() && e.soft_breaks().contains(&(i as u32)),
                todo,
            }
        })
        .collect()
}

/// The line that line `i` continues, or `i`.
fn head(lines: &[Line], i: usize) -> usize {
    (0..=i).rev().find(|&i| !lines[i].soft).unwrap_or(0)
}

/// Where the block starting at line `i` ends, with its notes or line breaks.
fn tail(lines: &[Line], i: usize) -> usize {
    (i + 1..lines.len())
        .find(|&j| !lines[j].soft)
        .unwrap_or(lines.len())
}

/// Where what's under the to-do at line `i` ends.
fn end(lines: &[Line], i: usize) -> usize {
    let level = lines[i].level();
    (i + 1..lines.len())
        .find(|&j| !lines[j].soft && lines[j].level() <= level)
        .unwrap_or(lines.len())
}

/// The to-do whose notes the caret's line is part of, as its line.
fn noted(lines: &[Line], line: usize) -> Option<usize> {
    let head = head(lines, line);
    (head != line && lines[head].todo.is_some()).then_some(head)
}

/// Sets the lines of each to-do's notes in under it, and returns whether the
/// editor changed. It isn't an undo step, and does nothing the second time.
fn set_in(e: &mut TextEdit) {
    let all = lines(e);
    let mut blocks: Vec<Block> = all.iter().map(|l| l.block).collect();
    for i in 0..all.len() {
        if all[i].soft {
            let head = head(&all, i);
            blocks[i] = match &all[head].todo {
                Some((todo, _)) => Block::Bullet(todo.level),
                None => blocks[head],
            };
        }
    }
    if all.iter().zip(&blocks).any(|(l, b)| l.block != *b) {
        e.set_blocks(blocks);
    }
}

/// The to-dos more than a level below the item above them, and the level each
/// fits at, as the server fits them (`fitLevels`).
fn misfits(lines: &[Line]) -> Vec<(usize, u8)> {
    let mut above: Vec<(u8, u8)> = Vec::new();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate().filter(|(_, l)| !l.soft) {
        let Some(was) = line.level() else {
            above.clear();
            continue;
        };
        above.retain(|a| a.0 < was);
        let most = above.last().map_or(0, |a| a.1 + 1);
        let now = if line.todo.is_some() {
            was.min(most)
        } else {
            was
        };
        above.push((was, now));
        if now != was {
            out.push((i, now));
        }
    }
    out
}

/// Gives each line its level, keeping the caret on its words.
fn relevel(e: &mut TextEdit, levels: &[(usize, u8)]) {
    e.undo_group(|e| {
        // From the last, so the lines before stay where they are.
        for &(i, level) in levels.iter().rev() {
            let all = lines(e);
            let line = &all[i];
            let (anchor, focus) = (e.anchor, e.focus);
            if let Some((todo, pill)) = &line.todo {
                let (id, label) = doc::todo_pill(Todo { level, ..*todo });
                let by = label.len() as isize - pill.len() as isize;
                let moved = |at: usize| match at {
                    at if at >= pill.end => at.saturating_add_signed(by),
                    at if at > pill.start => pill.start + label.len(),
                    at => at,
                };
                e.replace_with_pill(pill.clone(), id, &label);
                e.set_selection(moved(anchor), moved(focus));
            } else {
                e.set_caret(line.start);
                e.set_block(line.block.with_level(level));
                e.set_selection(anchor, focus);
            }
        }
    });
    set_in(e);
}

/// What the last key did to the editor's history.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Travel {
    Undo,
    Redo,
}

/// After any change: sets notes in, moves up to-dos that lost the one they
/// were under, and links addresses. Undo and redo take that move with them.
pub fn settle(e: &mut TextEdit, travel: Option<Travel>) {
    set_in(e);
    let misfits = misfits(&lines(e));
    if !misfits.is_empty() {
        match travel {
            Some(Travel::Undo) => e.undo(),
            Some(Travel::Redo) => e.redo(),
            None => relevel(e, &misfits),
        }
        set_in(e);
    }
    link_addresses(e);
}

/// Moves the to-do at the caret, with what's under it, a level in or out.
/// Whether the caret is on one or its notes.
pub fn indent(e: &mut TextEdit, by: i8) -> bool {
    let all = lines(e);
    let line = e.line_of_byte(e.focus);
    let i = head(&all, line);
    let Some((todo, _)) = &all[i].todo else {
        return false;
    };
    let most = all[..i]
        .iter()
        .rfind(|l| !l.soft)
        .and_then(Line::level)
        .map_or(0, |l| l + 1);
    let under = i..end(&all, i);
    let deepest = all[under.clone()].iter().filter_map(Line::level).max();
    let room = 3 - (deepest.unwrap_or(todo.level) - todo.level);
    let level = todo.level.saturating_add_signed(by).min(most).min(room);
    if level != todo.level {
        let by = level as i8 - todo.level as i8;
        let levels: Vec<(usize, u8)> = under
            .filter_map(|i| Some((i, all[i].level()?.saturating_add_signed(by))))
            .collect();
        relevel(e, &levels);
    }
    true
}

/// Backspace before a nested to-do's words moves it out a level.
pub fn backspace(e: &mut TextEdit) -> bool {
    let at_words = e.anchor == e.focus
        && doc::todo_line(e, e.focus)
            .is_some_and(|(todo, pill)| todo.level > 0 && pill.end == e.focus);
    at_words && indent(e, -1)
}

/// Return in a to-do's notes: another line of them, or on an empty last line,
/// the next to-do. Whether the caret was in notes.
pub fn return_in_notes(e: &mut TextEdit) -> bool {
    let all = lines(e);
    let line = e.line_of_byte(e.focus);
    let Some(todo) = noted(&all, line) else {
        return false;
    };
    let last = line + 1 == tail(&all, todo) && all[line].start == all[line].end;
    e.undo_group(|e| {
        if last && e.anchor == e.focus {
            e.set_selection(all[line].start - 1, all[line].end);
            e.insert("");
            next_todo(e);
        } else {
            soft_break(e);
        }
    });
    true
}

/// Return on a to-do: another under its notes, or under it when it has to-dos
/// of its own. An empty one moves out a level, or ends the list. Whether the
/// caret was on one.
pub fn return_on_todo(e: &mut TextEdit) -> bool {
    let all = lines(e);
    let line = e.line_of_byte(e.focus);
    let Some((todo, pill)) = &all[line].todo else {
        return false;
    };
    let bare = tail(&all, line) == line + 1;
    if pill.end == all[line].end && bare {
        if todo.level > 0 {
            return indent(e, -1);
        }
        e.set_selection(pill.start, pill.end);
        e.insert("");
    } else {
        e.undo_group(next_todo);
    }
    true
}

/// Starts a to-do at the caret, or after the notes of the one it's at the end
/// of.
fn next_todo(e: &mut TextEdit) {
    let all = lines(e);
    let line = e.line_of_byte(e.focus);
    let i = head(&all, line);
    let Some((todo, pill)) = all[i].todo.clone() else {
        return;
    };
    let tail = tail(&all, i);
    let mut level = todo.level;
    if e.anchor == e.focus && (e.focus == all[i].end || line > i) {
        e.set_caret(all[tail - 1].end);
        if end(&all, i) > tail && pill.end < all[i].end {
            level += 1;
        }
    }
    e.insert("\n");
    let line = e.line_of_byte(e.focus);
    let soft = e.soft_breaks().iter().copied();
    let soft = soft.filter(|l| *l as usize != line).collect();
    e.set_soft_breaks(soft);
    crate::make_todo(e, level);
}

/// A line break that continues the block, as Shift-Return makes.
fn soft_break(e: &mut TextEdit) {
    e.key(
        &rune::KeyEvent {
            key: rune::Key::Enter,
            mods: rune::Mods {
                shift: true,
                ..rune::Mods::default()
            },
        },
        None,
    );
}

/// Pastes text into a to-do's notes, which keep its line breaks. Whether the
/// caret was in notes.
pub fn paste_in_notes(e: &mut TextEdit, text: &str) -> bool {
    if noted(&lines(e), e.line_of_byte(e.range().0)).is_none() {
        return false;
    }
    e.undo_group(|e| {
        for (i, line) in text.trim_end().lines().enumerate() {
            if i > 0 {
                soft_break(e);
            }
            e.insert(line);
        }
    });
    true
}

/// Ticks the to-do whose checkbox is pill `id`, and when that ticks it, the
/// open ones under it too. Returns the new checkboxes, its own first.
pub fn tick(e: &mut TextEdit, id: &str) -> Vec<String> {
    let all = lines(e);
    let pill = e.pills().find(|(_, p)| *p == id).map(|(range, _)| range);
    let found = pill.and_then(|pill| all.iter().position(|l| l.start == pill.start));
    let Some((i, (todo, _))) = found.and_then(|i| Some((i, all[i].todo.as_ref()?))) else {
        return Vec::new();
    };
    let checked = !todo.checked;
    let under = if checked { i..end(&all, i) } else { i..i + 1 };
    let ticked: Vec<Range<usize>> = all[under]
        .iter()
        .filter_map(|l| l.todo.as_ref())
        .filter(|(t, _)| t.checked != checked)
        .map(|(_, pill)| pill.clone())
        .collect();
    set_ticks(e, &ticked, checked)
}

/// Unticks the to-dos with these checkboxes, but for those changed since.
pub fn untick(e: &mut TextEdit, ids: &[String]) {
    let pills: Vec<Range<usize>> = e
        .pills()
        .filter(|(_, id)| ids.iter().any(|i| i == id))
        .map(|(range, _)| range)
        .collect();
    set_ticks(e, &pills, false);
}

fn set_ticks(e: &mut TextEdit, pills: &[Range<usize>], checked: bool) -> Vec<String> {
    let (anchor, focus) = (e.anchor, e.focus);
    let ids = e.undo_group(|e| {
        pills
            .iter()
            .filter_map(|pill| {
                let (todo, _) = doc::todo_line(e, pill.start)?;
                let (id, label) = doc::todo_pill(Todo { checked, ..todo });
                // ☐ and ☑ are the same length, so nothing else moves.
                e.replace_with_pill(pill.clone(), id.clone(), &label);
                Some(id)
            })
            .collect()
    });
    e.set_selection(anchor, focus);
    ids
}

/// The text that reads quietly: notes, and the words of finished to-dos, but
/// for the links in them.
pub fn quiet(e: &TextEdit) -> Vec<Range<usize>> {
    let all = lines(e);
    let links = e.marks().iter().filter(|m| matches!(m.mark, Mark::Link(_)));
    let links: Vec<&MarkRange> = links.collect();
    let mut out = Vec::new();
    for (i, line) in all.iter().enumerate() {
        let mut start = match &line.todo {
            Some((todo, pill)) if todo.checked => pill.end,
            None if noted(&all, i).is_some() => line.start,
            _ => continue,
        };
        for link in &links {
            if start < link.end && link.start < line.end {
                out.push(start..link.start.max(start));
                start = link.end;
            }
        }
        out.push(start..line.end);
    }
    out.retain(|range| range.start < range.end);
    out
}

// ── Links ──

/// A link the editor shows for an address in its text. It isn't the page's:
/// the page has the address, and every reader links it.
const AUTO: &str = "auto:";

/// The URL of a link that's the page's own.
pub fn own_link(url: &str) -> Option<&str> {
    (!url.is_empty() && !url.starts_with(AUTO)).then_some(url)
}

/// Where a link in an editor goes.
pub fn target(url: &str) -> &str {
    url.strip_prefix(AUTO).unwrap_or(url)
}

/// The web addresses in some text: from `http://` or `https://` to a space,
/// without the punctuation of the sentence they're in.
pub fn addresses(text: &str) -> Vec<Range<usize>> {
    let mut found = Vec::new();
    let mut from = 0;
    while let Some(at) = text[from..].find("http").map(|i| from + i) {
        from = at + 4;
        let rest = &text[at..];
        let Some(scheme) = ["https://", "http://"]
            .iter()
            .find(|s| rest.starts_with(**s))
        else {
            continue;
        };
        if text[..at].ends_with(char::is_alphanumeric) {
            continue;
        }
        let stop = |c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"');
        let mut url = &rest[..rest.find(stop).unwrap_or(rest.len())];
        while let Some(c) = url.chars().last() {
            let open = match c {
                ')' => '(',
                ']' => '[',
                '.' | ',' | ';' | ':' | '!' | '?' | '\'' | '’' | '”' | '*' | '_' => c,
                _ => break,
            };
            // A bracket opened in the address closes there.
            if open != c && url.matches(open).count() >= url.matches(c).count() {
                break;
            }
            url = &url[..url.len() - c.len_utf8()];
        }
        if url[scheme.len()..].starts_with(char::is_alphanumeric) {
            found.push(at..at + url.len());
        }
        from = at + url.len().max(4);
    }
    found
}

/// Shows the addresses in an editor's text as links, but for those in code or
/// linked already. It isn't an undo step.
pub fn link_addresses(e: &mut TextEdit) {
    let auto = |m: &MarkRange| matches!(&m.mark, Mark::Link(url) if url.starts_with(AUTO));
    let mut marks: Vec<MarkRange> = e.marks().iter().filter(|m| !auto(m)).cloned().collect();
    let found = addresses(&e.text).into_iter().filter(|range| {
        let code = e.blocks().get(e.line_of_byte(range.start)) == Some(&Block::Code);
        let taken = marks.iter().any(|m| {
            matches!(m.mark, Mark::Link(_) | Mark::Code | Mark::Pill(_))
                && m.start < range.end
                && range.start < m.end
        });
        !code && !taken
    });
    let links: Vec<MarkRange> = found
        .map(|range| {
            let url = format!("{AUTO}{}", &e.text[range.clone()]);
            MarkRange::new(range, Mark::Link(url))
        })
        .collect();
    if e.marks().iter().filter(|m| auto(m)).ne(links.iter()) {
        marks.extend(links);
        e.set_marks(marks);
    }
}

/// Some text as where a link goes, if it's an address: `example.com` too.
pub fn address_of(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() || text.contains(char::is_whitespace) {
        return None;
    }
    if ["https://", "http://", "mailto:", "notes:"]
        .iter()
        .any(|s| text.len() > s.len() && text.starts_with(s))
    {
        return Some(text.into());
    }
    let host = text.split(['/', '?', '#']).next().unwrap_or("");
    let (name, top) = host.rsplit_once('.')?;
    let fits = !name.is_empty()
        && top.len() >= 2
        && top.chars().all(char::is_alphabetic)
        && !text.contains(':');
    fits.then(|| format!("https://{text}"))
}

/// An address pasted over selected words links them. Whether it did.
pub fn paste_link(e: &mut TextEdit, text: &str) -> bool {
    let (a, b) = e.range();
    let text = text.trim();
    let one = addresses(text).first() == Some(&(0..text.len()));
    let words = &e.text[a..b];
    let code = e.blocks().get(e.line_of_byte(a)) == Some(&Block::Code);
    let over = e.pills().any(|(r, _)| r.start < b && a < r.end);
    // An address pasted over another replaces it.
    let replaces = addresses(words).first() == Some(&(0..words.len()));
    if !one || words.trim().is_empty() || words.contains('\n') || code || over || replaces {
        return false;
    }
    e.set_link(Some(text));
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn editor(blocks: Value) -> TextEdit {
        let blocks: Vec<Value> = blocks.as_array().unwrap().clone();
        let mut e = doc::editor(&doc::doc_of(&blocks));
        settle(&mut e, None);
        e
    }

    /// Each block's level, tick and words, with its notes.
    fn shape(e: &TextEdit) -> Vec<String> {
        doc::written(e)
            .iter()
            .map(|w| {
                let v: Value = serde_json::from_str(w).unwrap();
                let notes = v["notes"]["text"].as_str();
                format!(
                    "{}{}{}{}",
                    v["level"].as_u64().unwrap_or(0),
                    match v["type"].as_str().unwrap() {
                        "todo" if v["checked"] == true => "x",
                        "todo" => " ",
                        "bullet" => "-",
                        _ => "¶",
                    },
                    v["text"].as_str().unwrap(),
                    notes.map(|n| format!(": {n}")).unwrap_or_default()
                )
            })
            .collect()
    }

    fn todo(level: u8, text: &str) -> Value {
        json!({"type": "todo", "level": level, "text": text})
    }

    fn caret(e: &mut TextEdit, text: &str) {
        let at = e.text.find(text).unwrap() + text.len();
        e.set_caret(at);
    }

    #[test]
    fn a_to_do_moves_with_its_notes_and_whats_under_it() {
        let mut e = editor(json!([
            todo(0, "a"),
            {"type": "todo", "text": "b", "notes": {"text": "n1\n\nn2"}},
            todo(1, "c"),
            {"type": "bullet", "level": 2, "text": "point"},
            todo(0, "d"),
        ]));
        let before = shape(&e);
        assert_eq!(before, ["0 a", "0 b: n1\n\nn2", "1 c", "2-point", "0 d"]);
        // From its notes too; the caret stays on its words.
        caret(&mut e, "n2");
        assert!(indent(&mut e, 1));
        assert_eq!(shape(&e), ["0 a", "1 b: n1\n\nn2", "2 c", "3-point", "0 d"]);
        assert!(e.text[..e.focus].ends_with("n2"));
        // No deeper than one below the item above, or than four in all.
        assert!(indent(&mut e, 1));
        caret(&mut e, "a");
        assert!(indent(&mut e, 1));
        assert_eq!(shape(&e)[0..2], ["0 a", "1 b: n1\n\nn2"]);
        // One undo takes it all back.
        e.undo();
        settle(&mut e, Some(Travel::Undo));
        assert_eq!(shape(&e), before);
    }

    #[test]
    fn what_was_under_a_deleted_line_moves_up_and_comes_back() {
        let mut e = editor(json!([
            todo(0, "a"),
            todo(1, "b"),
            todo(2, "c"),
            todo(1, "d")
        ]));
        let at = e.text.find("b").unwrap();
        let line = e.line_range(e.line_of_byte(at));
        e.set_selection(line.start, line.end + 1);
        e.insert("");
        settle(&mut e, None);
        assert_eq!(shape(&e), ["0 a", "1 c", "1 d"]);
        e.undo();
        settle(&mut e, Some(Travel::Undo));
        assert_eq!(shape(&e), ["0 a", "1 b", "2 c", "1 d"]);
        e.redo();
        settle(&mut e, Some(Travel::Redo));
        assert_eq!(shape(&e), ["0 a", "1 c", "1 d"]);
    }

    #[test]
    fn return_writes_notes_and_starts_the_next_to_do() {
        let mut e = editor(json!([todo(0, "a"), todo(0, "z")]));
        caret(&mut e, "a");
        soft_break(&mut e);
        e.insert("one");
        settle(&mut e, None);
        assert!(return_in_notes(&mut e));
        e.insert("two");
        settle(&mut e, None);
        assert_eq!(shape(&e), ["0 a: one\ntwo", "0 z"]);
        // Return twice leaves the notes.
        assert!(return_in_notes(&mut e));
        settle(&mut e, None);
        assert!(return_in_notes(&mut e));
        e.insert("b");
        settle(&mut e, None);
        assert_eq!(shape(&e), ["0 a: one\ntwo", "0 b", "0 z"]);
        // After the words of one with notes, the next goes below them.
        caret(&mut e, "a");
        assert!(!return_in_notes(&mut e) && return_on_todo(&mut e));
        e.insert("c");
        settle(&mut e, None);
        assert_eq!(shape(&e), ["0 a: one\ntwo", "0 c", "0 b", "0 z"]);
        // And first among those under it.
        indent(&mut e, 1);
        caret(&mut e, "a");
        return_on_todo(&mut e);
        settle(&mut e, None);
        assert_eq!(shape(&e)[1..3], ["1 ", "1 c"]);
        // An empty one moves out, then ends the list.
        return_on_todo(&mut e);
        settle(&mut e, None);
        assert_eq!(shape(&e)[1..3], ["0 ", "1 c"]);
    }

    #[test]
    fn ticking_ticks_whats_under_and_undo_leaves_what_was_ticked() {
        let mut e = editor(json!([
            todo(0, "a"),
            {"type": "todo", "level": 1, "checked": true, "text": "b"},
            todo(1, "c"),
            todo(0, "d"),
        ]));
        let pill = |e: &TextEdit, n: usize| e.pills().nth(n).unwrap().1.to_string();
        let id = pill(&e, 0);
        let ticked = tick(&mut e, &id);
        assert_eq!(shape(&e), ["0xa", "1xb", "1xc", "0 d"]);
        untick(&mut e, &ticked);
        assert_eq!(shape(&e), ["0 a", "1xb", "1 c", "0 d"]);
        // Unticking is for that one only.
        let id = pill(&e, 0);
        tick(&mut e, &id);
        let id = pill(&e, 0);
        tick(&mut e, &id);
        assert_eq!(shape(&e), ["0 a", "1xb", "1xc", "0 d"]);
    }

    #[test]
    fn addresses_end_where_the_sentence_takes_over() {
        let found = |text: &str| -> Vec<String> {
            addresses(text)
                .into_iter()
                .map(|r| text[r].to_string())
                .collect()
        };
        assert_eq!(
            found("something like https://lnkd.in/p/guk4iWrM"),
            ["https://lnkd.in/p/guk4iWrM"]
        );
        assert_eq!(
            found("(see https://a.b/c_(d)), “https://é.fr/x?y=1#z”. http://h:8080/."),
            [
                "https://a.b/c_(d)",
                "https://é.fr/x?y=1#z",
                "http://h:8080/"
            ]
        );
        assert!(found("https:// http https://. xhttps://a.b").is_empty());
        assert_eq!(
            address_of(" example.com/a "),
            Some("https://example.com/a".into())
        );
        for words in ["Camp plan", "v1.2", "plan", "https://", ""] {
            assert_eq!(address_of(words), None, "{words}");
        }
    }

    #[test]
    fn addresses_show_as_links_and_are_saved_as_typed() {
        let text = "see https://a.example/b_c now";
        let blocks = json!([
            {"type": "todo", "text": text, "notes": {"text": "or https://b.example."}},
            {"type": "paragraph", "text": "https://c.example",
             "marks": [{"from": 0, "to": 17, "type": "link", "url": "https://d.example"}]},
            {"type": "code", "text": "https://e.example"},
        ]);
        let mut e = editor(blocks.clone());
        let links = |e: &TextEdit| -> Vec<String> {
            let marks = e.marks().iter();
            let urls = marks.filter_map(|m| m.mark.link_url());
            urls.map(|u| target(u).to_string()).collect()
        };
        assert_eq!(
            links(&e),
            [
                "https://a.example/b_c",
                "https://b.example",
                "https://d.example"
            ]
        );
        let saved: Vec<Value> = doc::written(&e)
            .iter()
            .map(|w| serde_json::from_str(w).unwrap())
            .collect();
        assert_eq!(Value::Array(saved), blocks);
        // It follows typing.
        caret(&mut e, "b_c");
        e.insert("/d");
        settle(&mut e, None);
        assert_eq!(links(&e)[0], "https://a.example/b_c/d");

        // Pasted over words, an address links them.
        let at = e.text.find("now").unwrap();
        e.set_selection(at, at + 3);
        assert!(!paste_link(&mut e, "two words") && paste_link(&mut e, "https://f.example\n"));
        settle(&mut e, None);
        assert_eq!(links(&e)[1], "https://f.example");
        assert!(doc::written(&e)[0].contains(r#""url":"https://f.example""#));
    }
}

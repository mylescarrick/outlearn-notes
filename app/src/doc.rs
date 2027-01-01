//! Rich pages in the editor (`spec/rich-format.md`). Each rich block is one
//! editor paragraph (a code block one per line, a paragraph's line breaks
//! soft breaks), so blocks map to and from a `TextEdit`'s lines directly.
//! Marks count code points in a block's text; the editor counts bytes in
//! its whole text.
//!
//! A block's content is its JSON without `id` and `rev`, normalized as the
//! server writes it, so comparing contents tells whether a block changed.
//!
//! The editor has no to-do line, so a to-do is a paragraph that starts with
//! a checkbox pill (an atomic chip, [`todo_pill`]); a page link is a pill
//! whose id is `page:<page id>`. Its notes are the soft lines after it
//! (`outline.rs`).

use std::ops::Range;
use std::sync::atomic::{AtomicUsize, Ordering};

use rune::{Block, Mark, MarkRange, TextEdit};
use serde_json::{Map, Value, json};

use crate::api;
use crate::rich::{Base, Doc};

/// Whether the rich editor edits this block; the rest are objects (images,
/// Markdown blocks, code with a language, kinds it doesn't know).
pub fn editable(b: &api::Block) -> bool {
    match b.kind() {
        "paragraph" | "heading" | "bullet" | "numbered" | "todo" | "quote" | "rule" => true,
        "code" => !b.rest.contains_key("lang"),
        _ => false,
    }
}

/// A block's content: its fields but `id` and `rev`, with its text.
pub fn content(b: &api::Block) -> Value {
    let mut map = b.rest.clone();
    map.remove("rev");
    let texty = matches!(
        b.kind(),
        "paragraph" | "heading" | "bullet" | "numbered" | "todo" | "quote" | "code" | "markdown"
    );
    if texty || !b.text.is_empty() {
        map.insert("text".into(), b.text.clone().into());
    }
    if b.kind() == "todo" && b.text.contains('\n') {
        return one_line(map);
    }
    Value::Object(map)
}

/// A to-do whose words have line breaks, with the lines after the first as
/// the start of its notes, which is how the editor shows and saves them.
fn one_line(todo: Map<String, Value>) -> Value {
    let all = doc_of(&[Value::Object(todo.clone())]);
    let back = blocks_of(&all).into_iter().next();
    back.map_or(Value::Object(todo), |(v, _)| v)
}

/// How deep some content (as [`canon`] writes it) is in a list, if it's in one.
pub fn level_of(canon: &str) -> Option<u64> {
    let v: Value = serde_json::from_str(canon).ok()?;
    matches!(v["type"].as_str()?, "todo" | "bullet" | "numbered")
        .then(|| v["level"].as_u64().unwrap_or(0))
}

/// Content as a comparable string (serde_json sorts the keys).
pub fn canon(v: &Value) -> String {
    v.to_string()
}

pub fn base_of(b: &api::Block) -> Base {
    Base {
        id: b.id.clone(),
        text: b.text.clone(),
        canon: canon(&content(b)),
        rev: b.rev(),
    }
}

fn block_kind(v: &Value) -> Block {
    let level = |d: u64| v.get("level").and_then(Value::as_u64).unwrap_or(d) as u8;
    match v.get("type").and_then(Value::as_str).unwrap_or("paragraph") {
        "heading" => Block::Heading(level(1)),
        "bullet" => Block::Bullet(level(0)),
        "numbered" => Block::Numbered(level(0)),
        "quote" => Block::Quote,
        "code" => Block::Code,
        "rule" => Block::Rule,
        _ => Block::Paragraph,
    }
}

/// Byte offset of code point `cp` in `text`.
fn byte_at(text: &str, cp: usize) -> usize {
    text.char_indices().nth(cp).map_or(text.len(), |(i, _)| i)
}

/// Code point index of byte offset `byte` in `text`.
fn cp_at(text: &str, byte: usize) -> usize {
    text[..byte.min(text.len())].chars().count()
}

fn mark_of(m: &Value) -> Option<Mark> {
    Some(match m.get("type")?.as_str()? {
        "bold" => Mark::Bold,
        "italic" => Mark::Italic,
        "strike" => Mark::Strike,
        "code" => Mark::Code,
        "underline" => Mark::Underline,
        "link" => Mark::Link(m.get("url")?.as_str()?.into()),
        "page" => Mark::Pill(format!("page:{}", m.get("page")?.as_str()?)),
        "color" => Mark::Color(m.get("color")?.as_str()?.into()),
        _ => return None,
    })
}

fn json_of(m: &Mark) -> Option<Map<String, Value>> {
    let mut out = Map::new();
    let (kind, extra) = match m {
        Mark::Bold => ("bold", None),
        Mark::Italic => ("italic", None),
        Mark::Strike => ("strike", None),
        Mark::Code => ("code", None),
        Mark::Underline => ("underline", None),
        // An address in the text, which the page doesn't mark.
        Mark::Link(url) if crate::outline::own_link(url).is_none() => return None,
        Mark::Link(url) => match url.strip_prefix("notes:") {
            Some(page) => ("page", Some(("page", page.to_string()))),
            None => ("link", Some(("url", url.clone()))),
        },
        // A to-do's checkbox is the block's type, not a mark.
        Mark::Pill(id) => (
            "page",
            Some(("page", id.strip_prefix("page:")?.to_string())),
        ),
        Mark::Color(c) => ("color", Some(("color", c.to_lowercase()))),
        _ => return None,
    };
    out.insert("type".into(), kind.into());
    if let Some((k, v)) = extra {
        out.insert(k.into(), v.into());
    }
    Some(out)
}

/// A to-do's checkbox: whether it's ticked and the to-do's level.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Todo {
    pub checked: bool,
    pub level: u8,
}

/// Pill ids must be unique in an editor, so a click finds its own checkbox.
static NEXT_TODO: AtomicUsize = AtomicUsize::new(0);

/// A to-do checkbox pill: its id (`todo:<checked>:<level>:<n>`) and label,
/// indented by its level.
pub fn todo_pill(todo: Todo) -> (String, String) {
    let n = NEXT_TODO.fetch_add(1, Ordering::Relaxed);
    let id = format!("todo:{}:{}:{n}", u8::from(todo.checked), todo.level);
    let label = format!(
        "{}{}",
        "\u{2003}\u{2002}".repeat(todo.level as usize),
        if todo.checked { "\u{2611}" } else { "\u{2610}" }
    );
    (id, label)
}

/// The to-do a pill id names, if it's a checkbox.
pub fn todo_of(id: &str) -> Option<Todo> {
    let mut parts = id.strip_prefix("todo:")?.split(':');
    let checked = parts.next()? == "1";
    let level = parts.next()?.parse().ok()?;
    Some(Todo { checked, level })
}

/// The checkbox pill starting at byte `line_start`, if that line is a to-do.
fn todo_at(marks: &[MarkRange], line_start: usize) -> Option<(Todo, Range<usize>)> {
    marks.iter().find_map(|m| match &m.mark {
        Mark::Pill(id) if m.start == line_start => Some((todo_of(id)?, m.range())),
        _ => None,
    })
}

/// The to-do whose checkbox starts the editor line holding byte `at`, with
/// the checkbox's range.
pub fn todo_line(edit: &TextEdit, at: usize) -> Option<(Todo, Range<usize>)> {
    let start = edit.text[..at.min(edit.text.len())]
        .rfind('\n')
        .map_or(0, |i| i + 1);
    todo_at(edit.marks(), start)
}

/// A run's blocks (contents, as from [`content`]) as editor lines.
pub fn doc_of(blocks: &[Value]) -> Doc {
    let mut doc = Doc::default();
    for v in blocks {
        let kind = block_kind(v);
        let words = v.get("text").and_then(Value::as_str).unwrap_or("");
        let todo = (v["type"] == "todo").then(|| Todo {
            checked: v["checked"] == true,
            level: v["level"].as_u64().unwrap_or(0).min(3) as u8,
        });
        let notes = todo.and_then(|_| v["notes"]["text"].as_str());
        let text = match notes {
            Some(notes) => format!("{words}\n{notes}"),
            None => words.to_string(),
        };
        let start = if doc.blocks.is_empty() {
            0
        } else {
            doc.text.push('\n');
            doc.text.len()
        };
        for (i, _) in text.split('\n').enumerate() {
            if i > 0 && kind != Block::Code {
                doc.soft.push((doc.blocks.len()) as u32);
            }
            doc.blocks.push(match todo {
                // A line of its notes, set in under it.
                Some(todo) if i > 0 => Block::Bullet(todo.level),
                _ => kind,
            });
        }
        let start = match todo {
            Some(todo) => {
                let (id, label) = todo_pill(todo);
                doc.text.push_str(&label);
                doc.marks
                    .push(MarkRange::new(start..start + label.len(), Mark::Pill(id)));
                start + label.len()
            }
            _ => start,
        };
        doc.text.push_str(&text);
        let parts = [
            (start, words, v.get("marks")),
            (
                start + words.len() + 1,
                notes.unwrap_or(""),
                v["notes"].get("marks"),
            ),
        ];
        for (start, text, marks) in parts {
            for m in marks.and_then(Value::as_array).into_iter().flatten() {
                let (Some(from), Some(to), Some(mark)) =
                    (m["from"].as_u64(), m["to"].as_u64(), mark_of(m))
                else {
                    continue;
                };
                let range =
                    start + byte_at(text, from as usize)..start + byte_at(text, to as usize);
                doc.marks.push(MarkRange::new(range, mark));
            }
        }
    }
    doc
}

/// An editor for a rich run: Markdown's formatting plus underline and colour.
pub fn editor(doc: &Doc) -> TextEdit {
    // The allow-lists drop marks they don't allow, so the marks go in last.
    let mut edit = TextEdit::from_parts(doc.text.clone(), vec![], doc.blocks.clone())
        .with_soft_breaks(doc.soft.clone())
        .allow_marks([
            Mark::Bold,
            Mark::Italic,
            Mark::Underline,
            Mark::Strike,
            Mark::Code,
            Mark::Link(String::new()),
            Mark::Pill(String::new()),
        ])
        .allow_color(true)
        .allow_blocks(crate::rich::ALLOWED_BLOCKS);
    edit.set_marks(doc.marks.clone());
    crate::outline::link_addresses(&mut edit);
    edit
}

/// The editor's lines as rich block contents, each with the lines it came
/// from. Empty paragraphs separate nothing and are dropped.
pub fn blocks_of(doc: &Doc) -> Vec<(Value, Range<usize>)> {
    // Each block with its lines, the bytes of its text, and those of a to-do's
    // notes.
    let mut out: Vec<(Value, Range<usize>, Range<usize>, Option<Range<usize>>)> = Vec::new();
    let mut start = 0;
    for (i, line) in doc.text.split('\n').enumerate() {
        let range = start..start + line.len();
        start = range.end + 1;
        let kind = doc.blocks.get(i).copied().unwrap_or(Block::Paragraph);
        let todo = (kind == Block::Paragraph)
            .then(|| todo_at(&doc.marks, range.start))
            .flatten();
        // A checkbox starts a to-do, so its line never continues the one above.
        let soft = doc.soft.contains(&(i as u32)) && todo.is_none();
        if let Some((v, lines, _, notes)) = out.last_mut()
            && soft
            && lines.end == i
            && v["type"] == "todo"
        {
            lines.end = i + 1;
            notes.get_or_insert(range.clone()).end = range.end;
            continue;
        }
        let last_kind = out.last().map(|(v, ..)| block_kind(v));
        let joins = matches!(out.last(), Some((_, lines, ..)) if lines.end == i)
            && ((kind == Block::Code && last_kind == Some(Block::Code))
                || (soft && last_kind == Some(kind) && kind != Block::Rule));
        if joins {
            let (v, lines, bytes, _) = out.last_mut().expect("joins one");
            let text = v["text"].as_str().unwrap_or("").to_string();
            v["text"] = format!("{text}\n{line}").into();
            lines.end = i + 1;
            bytes.end = range.end;
            continue;
        }
        let mut v = Map::new();
        let (kind_name, level) = match kind {
            Block::Heading(l) => ("heading", Some(l.clamp(1, 6))),
            Block::Bullet(l) => ("bullet", (l > 0).then_some(l)),
            Block::Numbered(l) => ("numbered", (l > 0).then_some(l)),
            Block::Quote => ("quote", None),
            Block::Code => ("code", None),
            Block::Rule => ("rule", None),
            _ => ("paragraph", None),
        };
        if let Some((todo, pill)) = todo {
            v.insert("type".into(), "todo".into());
            if todo.level > 0 {
                v.insert("level".into(), todo.level.into());
            }
            if todo.checked {
                v.insert("checked".into(), true.into());
            }
            v.insert("text".into(), doc.text[pill.end..range.end].into());
            out.push((Value::Object(v), i..i + 1, pill.end..range.end, None));
            continue;
        }
        if kind == Block::Paragraph && line.trim().is_empty() {
            continue;
        }
        v.insert("type".into(), kind_name.into());
        if let Some(l) = level {
            v.insert("level".into(), l.into());
        }
        if kind != Block::Rule {
            v.insert("text".into(), line.into());
        }
        out.push((Value::Object(v), i..i + 1, range, None));
    }
    out.into_iter()
        .map(|(mut v, lines, bytes, notes)| {
            if v.get("type").and_then(Value::as_str) != Some("code")
                && v.get("type").and_then(Value::as_str) != Some("rule")
            {
                let marks = marks_in(doc, &bytes);
                if !marks.is_empty() {
                    v["marks"] = Value::Array(marks);
                }
            }
            // Without the blank lines at their end, as the server keeps them.
            let text = notes
                .as_ref()
                .map_or("", |n| doc.text[n.clone()].trim_end());
            if let Some(notes) = notes
                && !text.is_empty()
            {
                v["notes"] = json!({ "text": text });
                let marks = marks_in(doc, &(notes.start..notes.start + text.len()));
                if !marks.is_empty() {
                    v["notes"]["marks"] = Value::Array(marks);
                }
            }
            (v, lines)
        })
        .collect()
}

/// The marks over `bytes` of the doc's text, as code points of that block,
/// merged and sorted as the server writes them.
fn marks_in(doc: &Doc, bytes: &Range<usize>) -> Vec<Value> {
    let text = &doc.text[bytes.clone()];
    let mut marks: Vec<(String, u64, u64, Map<String, Value>)> = doc
        .marks
        .iter()
        .filter_map(|m| {
            let from = m.start.max(bytes.start);
            let to = m.end.min(bytes.end);
            if from >= to {
                return None;
            }
            let json = json_of(&m.mark)?;
            let key = format!("{json:?}");
            let from = cp_at(text, from - bytes.start) as u64;
            let to = cp_at(text, to - bytes.start) as u64;
            Some((key, from, to, json))
        })
        .collect();
    marks.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
    let mut merged: Vec<(String, u64, u64, Map<String, Value>)> = Vec::new();
    for m in marks {
        match merged.last_mut() {
            Some(last) if last.0 == m.0 && m.1 <= last.2 => last.2 = last.2.max(m.2),
            _ => merged.push(m),
        }
    }
    let kind = |m: &Map<String, Value>| m["type"].as_str().unwrap_or("").to_string();
    merged.sort_by(|a, b| a.1.cmp(&b.1).then(kind(&a.3).cmp(&kind(&b.3))));
    merged
        .into_iter()
        .map(|(_, from, to, json)| {
            let mut m = Map::new();
            m.insert("from".into(), from.into());
            m.insert("to".into(), to.into());
            m.extend(json);
            Value::Object(m)
        })
        .collect()
}

/// A simple page's block as the blocks the server makes of it on a rich page,
/// without IDs. `None` if the editor can't read it.
pub fn as_rich(markdown: &str) -> Option<Vec<api::Block>> {
    blocks_of(&crate::rich::parse(markdown)?)
        .into_iter()
        .map(|(mut v, _)| {
            v["id"] = "".into();
            serde_json::from_value(v).ok()
        })
        .collect()
}

/// A run's blocks as comparable contents.
pub fn written(edit: &TextEdit) -> Vec<String> {
    blocks_of(&Doc::of(edit))
        .iter()
        .map(|(v, _)| canon(v))
        .collect()
}

/// Whether two blocks side by side in one editor still read back as two:
/// adjacent code blocks would merge.
pub fn stay_apart(a: &api::Block, b: &api::Block) -> bool {
    !(a.kind() == "code" && b.kind() == "code")
}

/// The edits that turn `base` into `new` (contents from [`written`]).
/// Blocks that read the same keep their IDs, matched by longest common
/// subsequence so an edit in one place never rewrites blocks elsewhere.
/// Between matches, changed blocks are replaced in place and the rest
/// deleted or inserted; replacements and deletions name the revision they
/// were based on, so the server refuses them if the block changed since. They
/// say when a to-do has no notes, as the server keeps those an edit leaves out.
pub fn diff(base: &[Base], new: &[String], anchor: Option<&str>) -> Vec<api::Edit> {
    let (n, m) = (base.len(), new.len());
    // lcs[i][j]: the longest match of base[i..] and new[j..].
    let mut lcs = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if base[i].canon == new[j] {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let value = |s: &String, noted: bool| {
        let mut v: Value = serde_json::from_str(s).unwrap_or(json!({}));
        if (noted || v["type"] == "todo") && v.get("notes").is_none() {
            v["notes"] = Value::Null;
        }
        v
    };
    let mut edits = Vec::new();
    // The block new ones go after: the last kept or replaced block.
    let mut after: Option<String> = anchor.map(String::from);
    let (mut i, mut j) = (0, 0);
    loop {
        // The gap up to the next matched pair (or the end).
        let (gi, gj) = (i, j);
        while i < n && j < m && base[i].canon != new[j] {
            if lcs[i + 1][j] >= lcs[i][j + 1] {
                i += 1;
            } else {
                j += 1;
            }
        }
        if i == n || j == m {
            (i, j) = (n, m);
        }
        let (old, added) = (&base[gi..i], &new[gj..j]);
        for (b, v) in old.iter().zip(added) {
            edits.push(api::Edit::ReplaceBlock {
                block: b.id.clone(),
                value: value(v, b.canon.contains("\"notes\":")),
                rev: b.rev,
            });
            after = Some(b.id.clone());
        }
        for b in old.iter().skip(added.len()) {
            edits.push(api::Edit::DeleteBlock {
                block: b.id.clone(),
                rev: b.rev,
            });
        }
        if added.len() > old.len() {
            edits.push(api::Edit::InsertBlocks {
                id: None,
                after: after.clone(),
                values: added[old.len()..].iter().map(|v| value(v, false)).collect(),
            });
        }
        if i == n {
            return edits;
        }
        // A matched pair: kept as it is.
        after = Some(base[i].id.clone());
        i += 1;
        j += 1;
    }
}

/// A page as Markdown, to read. Underline and colour drop out, as in the
/// Markdown the server derives (`spec/rich-format.md`).
pub fn markdown(page: &api::Page) -> String {
    if !page.is_rich() {
        let blocks: Vec<&str> = page.blocks.iter().map(|b| b.text.as_str()).collect();
        return blocks.join("\n\n");
    }
    let mut out: Vec<String> = Vec::new();
    // Text blocks convert together, so a list stays one list.
    let mut run: Vec<Value> = Vec::new();
    let flush = |run: &mut Vec<Value>, out: &mut Vec<String>| {
        out.extend(
            crate::rich::groups(&doc_of(run))
                .into_iter()
                .map(|g| g.text),
        );
        run.clear();
    };
    let mut after_todo = false;
    for b in &page.blocks {
        let mut value = content(b);
        link_pages(&mut value);
        let todo = b.kind() == "todo";
        if editable(b) && !todo {
            run.push(value);
            after_todo = false;
            continue;
        }
        flush(&mut run, &mut out);
        let field = |key: &str| b.rest.get(key).and_then(Value::as_str).unwrap_or("");
        match b.kind() {
            "todo" => {
                let level = b.rest.get("level").and_then(Value::as_u64).unwrap_or(0);
                let ticked = b.rest.get("checked").and_then(Value::as_bool) == Some(true);
                let indent = "  ".repeat(level.min(3) as usize);
                let mut item = format!(
                    "{indent}- [{}] {}",
                    if ticked { "x" } else { " " },
                    line(&value)
                );
                for l in notes(&mut value["notes"]).lines() {
                    item.push_str(&if l.is_empty() {
                        "\n".into()
                    } else {
                        format!("\n{indent}  {l}")
                    });
                }
                match out.last_mut() {
                    Some(list) if after_todo => *list = format!("{list}\n{item}"),
                    _ => out.push(item),
                }
            }
            "code" => {
                let fence = if b.text.contains("```") {
                    "~~~~"
                } else {
                    "```"
                };
                out.push(format!("{fence}{}\n{}\n{fence}", field("lang"), b.text));
            }
            "image" => out.push(format!(
                "![{}](att:{})",
                field("caption"),
                field("attachment")
            )),
            "table" => out.push(table(&value)),
            "markdown" => out.push(b.text.clone()),
            kind => out.push(format!("*Unsupported block: {kind}*")),
        }
        after_todo = todo;
    }
    flush(&mut run, &mut out);
    out.join("\n\n")
}

/// Some of a page, to read or to change on its own.
#[derive(Debug, PartialEq)]
pub struct Part {
    /// The block it is, when it's a to-do or its words can be changed as text.
    pub block: Option<usize>,
    /// Whether it's a list item, so sits close to the next.
    pub item: bool,
    /// Columns it's set in by.
    pub indent: usize,
    pub markdown: String,
}

/// A page with only these of its blocks.
pub fn with_blocks(page: &api::Page, blocks: &[api::Block]) -> api::Page {
    api::Page {
        blocks: blocks.to_vec(),
        ..page.clone()
    }
}

/// Splits a page into the blocks whose words can be changed and runs of the
/// rest. It leaves out a first heading that only repeats the title, for a
/// screen that shows the title already.
pub fn parts(page: &api::Page) -> Vec<Part> {
    let rich = page.is_rich();
    let mut parts = Vec::new();
    let mut run: Vec<api::Block> = Vec::new();
    let flush = |run: &mut Vec<api::Block>, parts: &mut Vec<Part>| {
        let markdown = markdown(&with_blocks(page, run));
        if !markdown.trim().is_empty() {
            parts.push(Part {
                block: None,
                item: false,
                indent: 0,
                markdown,
            });
        }
        run.clear();
    };
    // How far each level of a numbered list has counted.
    let mut counts: Vec<u64> = Vec::new();
    for (i, b) in page.blocks.iter().enumerate() {
        let (words, item) = match b.kind() {
            "paragraph" | "heading" | "quote" => (true, false),
            "bullet" | "numbered" => (true, true),
            "" if !rich => (crate::rich::canonical(&b.text).is_some(), false),
            _ => (false, false),
        };
        if b.kind() == "todo" {
            flush(&mut run, &mut parts);
            // The server leaves out empty ones.
            if !b.text.trim().is_empty() {
                parts.push(Part {
                    block: Some(i),
                    item: true,
                    indent: 0,
                    markdown: markdown(&with_blocks(page, std::slice::from_ref(b))),
                });
            }
            continue;
        }
        if !words {
            counts.clear();
            run.push(b.clone());
            continue;
        }
        flush(&mut run, &mut parts);
        let mut alone = b.clone();
        let mut level = 0;
        if item && let Some(set_in) = alone.rest.remove("level") {
            level = set_in.as_u64().unwrap_or(0).min(3) as usize;
        }
        let mut markdown = markdown(&with_blocks(page, &[alone]));
        if item {
            counts.resize(level + 1, 0);
            if b.kind() == "numbered" {
                counts[level] += 1;
                if let Some(rest) = markdown.strip_prefix("1.") {
                    markdown = format!("{}.{rest}", counts[level]);
                }
            } else {
                counts[level] = 0;
            }
        } else {
            counts.clear();
        }
        let title = i == 0
            && markdown
                .strip_prefix("# ")
                .is_some_and(|h| h.trim() == page.title.trim());
        if !title && !markdown.trim().is_empty() {
            parts.push(Part {
                block: Some(i),
                item,
                indent: 2 * level,
                markdown,
            });
        }
    }
    flush(&mut run, &mut parts);
    parts
}

/// An editor for a block [`parts`] says can be changed, or for a new
/// paragraph. Formatting stays on the words that stay.
pub fn block_editor(block: Option<&api::Block>, rich: bool) -> TextEdit {
    let mut edit = match block {
        Some(b) if rich => editor(&doc_of(&[content(b)])),
        Some(b) => crate::rich::parse(&b.text).unwrap_or_default().editor(),
        None if rich => editor(&doc_of(&[json!({ "type": "paragraph", "text": "" })])),
        None => Doc {
            blocks: vec![Block::Paragraph],
            ..Doc::default()
        }
        .editor(),
    };
    // In a list, Return starts the next item.
    let list = |b: &Block| matches!(b, Block::Bullet(_) | Block::Numbered(_));
    edit.set_return_inserts_newline(edit.blocks().iter().any(list));
    edit.set_caret(edit.text.len());
    edit
}

/// What's in an editor from [`block_editor`] as blocks, which have no IDs yet.
pub fn typed(edit: &TextEdit, rich: bool) -> Vec<api::Block> {
    let doc = Doc::of(edit);
    if !rich {
        let block = |g: crate::rich::Group| api::Block {
            id: String::new(),
            text: g.text,
            rest: Map::new(),
        };
        return crate::rich::groups(&doc).into_iter().map(block).collect();
    }
    let says = |v: &Value| v["text"].as_str().is_none_or(|t| !t.trim().is_empty());
    blocks_of(&doc)
        .into_iter()
        .filter(|(v, _)| says(v))
        .filter_map(|(mut v, _)| {
            v["id"] = "".into();
            serde_json::from_value(v).ok()
        })
        .collect()
}

/// An editor for a to-do's words or its notes: text with marks, no blocks.
pub fn text_editor(text: &api::Text) -> TextEdit {
    let block = json!({ "type": "paragraph", "text": text.text, "marks": text.marks });
    let mut edit = editor(&doc_of(&[block])).allow_blocks([]);
    edit.set_caret(edit.text.len());
    edit
}

/// What's in an editor from [`text_editor`].
pub fn text_of(edit: &TextEdit) -> api::Text {
    api::Text {
        text: edit.text.clone(),
        marks: marks_in(&Doc::of(edit), &(0..edit.text.len())),
    }
}

/// Some text with each run of spaces and line breaks as one space, and none at
/// its ends.
pub fn on_one_line(text: &api::Text) -> api::Text {
    let mut words = String::new();
    // Where each character went.
    let mut to = Vec::new();
    let (mut n, mut gap) = (0u64, false);
    for c in text.text.chars() {
        if c.is_whitespace() {
            gap = n > 0;
            to.push(n);
            continue;
        }
        if std::mem::take(&mut gap) {
            words.push(' ');
            n += 1;
        }
        to.push(n);
        words.push(c);
        n += 1;
    }
    to.push(n);
    let marks = text.marks.iter().filter_map(|mark| {
        let at = |key: &str| to.get(mark[key].as_u64()? as usize).copied();
        let (from, until) = (at("from")?, at("to")?);
        let mut mark = mark.clone();
        mark["from"] = from.into();
        mark["to"] = until.into();
        (from < until).then_some(mark)
    });
    api::Text {
        marks: marks.collect(),
        text: words,
    }
}

/// Where the `[` of each task item is in some Markdown, leaving out empty
/// ones as the server does.
pub fn tasks(markdown: &str) -> Vec<usize> {
    use pulldown_cmark::{Event, Options, Parser};
    Parser::new_ext(markdown, Options::ENABLE_TASKLISTS)
        .into_offset_iter()
        .filter(|(event, _)| matches!(event, Event::TaskListMarker(_)))
        .map(|(_, range)| range)
        .filter(|range| {
            let after = markdown[range.end..].lines().next().unwrap_or("");
            !after.trim().is_empty()
        })
        .map(|range| range.start)
        .collect()
}

/// Part of a page's Markdown, set in by `indent` columns.
#[derive(Debug, PartialEq)]
pub enum Piece {
    /// The `n`th task item, on a line of its own, and its words' Markdown.
    Task {
        n: usize,
        indent: usize,
        words: String,
    },
    /// Anything else. The task items it holds count from `first`.
    Text {
        first: usize,
        indent: usize,
        markdown: String,
    },
}

/// Splits Markdown so each task item that's one line of a bullet list stands
/// alone. `tasks` is where they are, from [`tasks`]; the rest stay as text.
pub fn pieces(markdown: &str, tasks: &[usize]) -> Vec<Piece> {
    let indent_of = |line: &str| line.len() - line.trim_start().len();
    // Whether a line can't be more of the item above it.
    let ends_item = |line: Option<&&str>| {
        let Some(line) = line.map(|l| l.trim()) else {
            return true;
        };
        let number = line.trim_start_matches(|c: char| c.is_ascii_digit());
        line.is_empty()
            || ["- ", "* ", "+ "].iter().any(|m| line.starts_with(m))
            || (number.len() < line.len() && (number.starts_with(". ") || number.starts_with(") ")))
    };
    let mut pieces = Vec::new();
    // The lines of the text piece being read, set in as its first is.
    let mut text: Vec<&str> = Vec::new();
    let mut base = 0;
    let mut first = 0;
    let mut n = 0;
    let flush = |text: &mut Vec<&str>, pieces: &mut Vec<Piece>, first, indent| {
        let markdown = text.join("\n").trim_end().to_owned();
        if !markdown.is_empty() {
            pieces.push(Piece::Text {
                first,
                indent,
                markdown,
            });
        }
        text.clear();
    };
    let lines: Vec<&str> = markdown.split('\n').collect();
    let mut start = 0;
    for (i, line) in lines.iter().enumerate() {
        let end = start + line.len();
        let here = tasks[n..].iter().take_while(|at| **at < end).count();
        let indent = indent_of(line);
        if here == 1 {
            let bracket = tasks[n] - start;
            let marker = line[indent..bracket].trim_end();
            if ["-", "*", "+"].contains(&marker) && ends_item(lines.get(i + 1)) {
                flush(&mut text, &mut pieces, first, base);
                pieces.push(Piece::Task {
                    n,
                    indent,
                    words: line[bracket + 3..].trim().to_owned(),
                });
                n += 1;
                start = end + 1;
                continue;
            }
        }
        if !line.trim().is_empty() {
            if !text.is_empty() && indent < base {
                flush(&mut text, &mut pieces, first, base);
            }
            if text.is_empty() {
                (base, first) = (indent, n);
            }
            text.push(line.get(base..).unwrap_or(line));
        } else if !text.is_empty() {
            text.push("");
        }
        n += here;
        start = end + 1;
    }
    flush(&mut text, &mut pieces, first, base);
    pieces
}

/// The attachments a page shows as images (`att:<id>`).
pub fn images(page: &api::Page) -> Vec<String> {
    use pulldown_cmark::{Event, Parser, Tag};
    Parser::new(&markdown(page))
        .filter_map(|event| match event {
            Event::Start(Tag::Image { dest_url, .. }) if dest_url.starts_with("att:") => {
                Some(dest_url.into_string())
            }
            _ => None,
        })
        .collect()
}

/// Turns a block's `page` marks into `notes:` links.
fn link_pages(value: &mut Value) {
    for mark in value
        .get_mut("marks")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten()
    {
        if mark["type"] == "page" {
            let url = format!("notes:{}", mark["page"].as_str().unwrap_or(""));
            mark["type"] = "link".into();
            mark["url"] = url.into();
        }
    }
}

/// A to-do's notes as the Markdown paragraphs under it, after a blank line.
fn notes(value: &mut Value) -> String {
    if value["text"].as_str().is_none_or(str::is_empty) {
        return String::new();
    }
    link_pages(value);
    value["type"] = "paragraph".into();
    let mut doc = doc_of(std::slice::from_ref(value));
    // A blank line ends a paragraph.
    let lines: Vec<&str> = doc.text.split('\n').collect();
    let blank = |l: usize| lines[l].trim().is_empty();
    let soft = |l: &u32| !blank(*l as usize) && !blank(*l as usize - 1);
    doc.soft = doc.soft.iter().copied().filter(soft).collect();
    let paragraphs: Vec<String> = crate::rich::groups(&doc)
        .into_iter()
        .map(|g| g.text)
        .collect();
    format!("\n{}", paragraphs.join("\n\n"))
}

/// A to-do's or cell's text and marks as one line of Markdown.
fn line(value: &Value) -> String {
    let mut paragraph = value.clone();
    paragraph["type"] = "paragraph".into();
    crate::rich::groups(&doc_of(&[paragraph]))
        .into_iter()
        .map(|g| g.text.replace('\n', " "))
        .collect()
}

fn table(value: &Value) -> String {
    let mut lines = Vec::new();
    for (i, row) in value["rows"].as_array().into_iter().flatten().enumerate() {
        let cells: Vec<String> = row
            .as_array()
            .into_iter()
            .flatten()
            .map(|cell| {
                let mut cell = cell.clone();
                link_pages(&mut cell);
                // Text has its pipes escaped already; code doesn't.
                line(&cell).replace("\\|", "|").replace('|', "\\|")
            })
            .collect();
        lines.push(format!("| {} |", cells.join(" | ")));
        if i == 0 {
            let rule: Vec<&str> = (0..cells.len())
                .map(|c| match value["align"][c].as_str() {
                    Some("left") => ":--",
                    Some("center") => ":-:",
                    Some("right") => "--:",
                    _ => "---",
                })
                .collect();
            lines.push(format!("| {} |", rule.join(" | ")));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(json: &str) -> Vec<api::Block> {
        #[derive(serde::Deserialize)]
        struct Fixture {
            blocks: Vec<api::Block>,
        }
        let f: Fixture = serde_json::from_str(json).unwrap();
        f.blocks
    }

    fn fixture() -> Vec<api::Block> {
        read(include_str!("../../spec/fixtures/rich/basic.json"))
    }

    fn todos() -> Vec<api::Block> {
        read(include_str!("../../spec/fixtures/rich/todos.json"))
    }

    #[test]
    fn notes_round_trip_through_the_editor_and_read_as_markdown() {
        let contents: Vec<Value> = todos().iter().map(content).collect();
        let edit = editor(&doc_of(&contents));
        let back: Vec<Value> = blocks_of(&Doc::of(&edit))
            .into_iter()
            .map(|(v, _)| v)
            .collect();
        assert_eq!(back, contents);

        let page: api::Page = serde_json::from_value(json!({
            "id": "pg", "path": "p", "title": "P", "updatedAt": "", "format": "rich",
            "blocks": serde_json::to_value(
                serde_json::from_str::<Value>(include_str!("../../spec/fixtures/rich/todos.json"))
                    .unwrap()["blocks"].clone()
            ).unwrap(),
        }))
        .unwrap();
        let markdown = markdown(&page);
        for expected in [
            "  - [ ] Pick a host\n\n    Compare **prices** ✓ first:\n    \\- \\[the list\\](x) 1. Transistor\n\n    See the [plan](notes:pg_zz99yy88), or https://a.example/b_c_d?e=1\n    - [ ] Ask",
            "- [ ] Read https://lnkd.example/p/x_y\n\n  Just one line",
        ] {
            assert!(markdown.contains(expected), "{expected}\n---\n{markdown}");
        }
        assert_eq!(tasks(&markdown).len(), 5);
    }

    /// A to-do's words are one line; one written elsewhere with more keeps
    /// them all, and isn't a change until it's edited.
    #[test]
    fn a_to_dos_second_line_is_shown_as_notes() {
        let block: api::Block = serde_json::from_value(json!({
            "id": "a", "rev": 1, "type": "todo", "text": "one\ntwo ✓ b",
            "marks": [{"from": 10, "to": 11, "type": "bold"}], "notes": {"text": "three"},
        }))
        .unwrap();
        let expected = json!({"type": "todo", "text": "one", "notes": {
            "text": "two ✓ b\nthree", "marks": [{"from": 6, "to": 7, "type": "bold"}]}});
        assert_eq!(content(&block), expected);
        let edit = editor(&doc_of(&[content(&block)]));
        assert_eq!(written(&edit), [base_of(&block).canon]);
    }

    #[test]
    fn edits_say_when_a_to_dos_notes_go() {
        let base: Vec<Base> = todos().iter().map(base_of).collect();
        let new = |v: Value| vec![canon(&v)];
        let notes = |edits: &[api::Edit]| match edits {
            [api::Edit::ReplaceBlock { value, .. }] => value.get("notes").cloned(),
            [api::Edit::InsertBlocks { values, .. }] => values[0].get("notes").cloned(),
            other => panic!("{other:?}"),
        };
        let (read, plain) = (&base[5..], &base[4..5]);
        let todo = json!({"type": "todo", "text": "Read"});
        assert_eq!(
            notes(&diff(read, &new(todo.clone()), None)),
            Some(Value::Null)
        );
        assert_eq!(notes(&diff(&[], &new(todo), None)), Some(Value::Null));
        // As a paragraph with the notes in its text.
        let text = json!({"type": "paragraph", "text": "Read\nJust one line"});
        assert_eq!(
            notes(&diff(read, &new(text.clone()), None)),
            Some(Value::Null)
        );
        assert_eq!(notes(&diff(plain, &new(text), None)), None);
    }

    #[test]
    fn task_items_stand_alone_and_the_rest_of_the_page_stays_whole() {
        let source = "Intro\n\n- [ ] a **b**\n  - detail\n    - deeper\n  - [x] nested\n- after\n\n1. [ ] numbered\n\n```\n- [ ] code\n```\n\n* [ ] two\n  lines\n* [ ] last";
        let task = |n, indent, words: &str| Piece::Task {
            n,
            indent,
            words: words.into(),
        };
        let text = |first, indent, markdown: &str| Piece::Text {
            first,
            indent,
            markdown: markdown.into(),
        };
        let expected = [
            text(0, 0, "Intro"),
            task(0, 0, "a **b**"),
            text(1, 2, "- detail\n  - deeper"),
            task(1, 2, "nested"),
            text(
                2,
                0,
                "- after\n\n1. [ ] numbered\n\n```\n- [ ] code\n```\n\n* [ ] two\n  lines",
            ),
            task(4, 0, "last"),
        ];
        assert_eq!(pieces(source, &tasks(source)), expected);
        // An indented code block keeps its indent.
        assert_eq!(pieces("a\n\n    code", &[]), [text(0, 0, "a\n\n    code")]);
    }

    #[test]
    fn the_shared_fixtures_text_blocks_round_trip_through_the_editor() {
        let blocks = fixture();
        let editable: Vec<&api::Block> = blocks.iter().filter(|b| editable(b)).collect();
        assert_eq!(
            editable.iter().map(|b| b.kind()).collect::<Vec<_>>(),
            [
                "heading",
                "paragraph",
                "paragraph",
                "bullet",
                "bullet",
                "bullet",
                "todo",
                "todo"
            ],
            "the image, the table and code with a language stay objects"
        );
        let contents: Vec<Value> = editable.iter().map(|b| content(b)).collect();
        let doc = doc_of(&contents);
        // The editor holds the marks where the text is: \"✓\" is 3 bytes, 1 code point.
        let red = doc
            .marks
            .iter()
            .find(|m| matches!(&m.mark, Mark::Color(_)))
            .unwrap();
        assert_eq!(&doc.text[red.start..red.end], "red");
        // A to-do starts with its checkbox, a page link is a chip, and a to-do
        // whose text starts with "[ ]" keeps it as text.
        let pills: Vec<(&str, &str)> = doc
            .marks
            .iter()
            .filter_map(|m| Some((&doc.text[m.range()], m.mark.pill_id()?)))
            .collect();
        assert_eq!(pills[0], ("plan", "page:pg_zz99yy88"));
        assert_eq!(
            todo_of(pills[1].1),
            Some(Todo {
                checked: true,
                level: 0
            })
        );
        assert_eq!(pills[1].0, "\u{2611}");
        assert_eq!(
            todo_of(pills[2].1),
            Some(Todo {
                checked: false,
                level: 1
            })
        );
        assert!(doc.text.contains("\u{2610}[ ] is text"));
        // Through the editor itself, which drops marks a field doesn't allow.
        let back: Vec<Value> = blocks_of(&Doc::of(&editor(&doc)))
            .into_iter()
            .map(|(v, _)| v)
            .collect();
        assert_eq!(back, contents);
    }

    #[test]
    fn line_breaks_code_lines_and_empty_paragraphs() {
        let contents = vec![
            json!({"type": "paragraph", "text": "two\nlines"}),
            json!({"type": "code", "text": "a\n\nb"}),
            json!({"type": "quote", "text": "q"}),
            json!({"type": "rule"}),
        ];
        let mut doc = doc_of(&contents);
        assert_eq!(doc.text, "two\nlines\na\n\nb\nq\n");
        assert_eq!(doc.soft, [1]);
        let back: Vec<Value> = blocks_of(&doc).into_iter().map(|(v, _)| v).collect();
        assert_eq!(back, contents);
        // An empty paragraph between blocks is dropped.
        doc.text.push('\n');
        doc.blocks.push(Block::Paragraph);
        assert_eq!(blocks_of(&doc).len(), 4);
    }

    #[test]
    fn edits_name_the_revisions_they_replace() {
        let base: Vec<Base> = fixture()
            .iter()
            .filter(|b| editable(b))
            .map(base_of)
            .collect();
        let mut new: Vec<String> = base.iter().map(|b| b.canon.clone()).collect();
        assert!(diff(&base, &new, None).is_empty());
        // Removing one block and adding one elsewhere touches only those two.
        let mut moved = new.clone();
        moved.remove(3);
        moved.insert(0, canon(&json!({"type": "paragraph", "text": "Top"})));
        assert_eq!(
            diff(&base, &moved, Some("zz")),
            [
                api::Edit::InsertBlocks {
                    id: None,
                    after: Some("zz".into()),
                    values: vec![json!({"type": "paragraph", "text": "Top"})],
                },
                api::Edit::DeleteBlock {
                    block: "b2e4".into(),
                    rev: 1,
                },
            ]
        );
        new[1] = canon(&json!({"type": "paragraph", "text": "Changed"}));
        new.push(canon(&json!({"type": "paragraph", "text": "Added"})));
        let edits = diff(&base, &new, None);
        assert_eq!(
            edits,
            [
                api::Edit::ReplaceBlock {
                    block: "09c1".into(),
                    value: json!({"type": "paragraph", "text": "Changed"}),
                    rev: 4,
                },
                api::Edit::InsertBlocks {
                    id: None,
                    after: Some("f6a2".into()),
                    values: vec![json!({"type": "paragraph", "text": "Added"})],
                },
            ]
        );
        assert_eq!(
            serde_json::to_value(&edits[0]).unwrap(),
            json!({"op": "replace", "block": "09c1", "value": {"type": "paragraph", "text": "Changed"}, "rev": 4})
        );
    }

    #[test]
    fn a_rich_page_reads_as_markdown() {
        let page = api::Page {
            id: "pg_1".into(),
            path: "p".into(),
            title: "P".into(),
            tags: vec![],
            updated_at: String::new(),
            updated_by: None,
            format: "rich".into(),
            blocks: fixture(),
            todos: vec![],
        };
        let markdown = super::markdown(&page);
        for expected in [
            "# Notes app\n\nPlain, **bold**, red and underlined ✓.",
            "See the [plan](notes:pg_zz99yy88) and [example.com](https://example.com).",
            "- [x] Ship slice 5\n  - [ ] `[ ]` is text, not a box",
            "```ts\nconst a = 1\n\nconst b = 2\n```",
            "![Diagram](att:at_5h2k8d0w)",
            "| Slice | Blocks |\n| --- | --: |\n| **Tables** | a \\| b |",
        ] {
            assert!(markdown.contains(expected), "{expected}\n---\n{markdown}");
        }
        assert_eq!(images(&page), ["att:at_5h2k8d0w"]);
    }

    #[test]
    fn a_pages_text_is_changed_a_block_at_a_time() {
        let page = |format: &str, blocks: Value| -> api::Page {
            serde_json::from_value(json!({
                "id": "pg", "path": "p", "title": "Shed", "updatedAt": "",
                "format": format, "blocks": blocks,
            }))
            .unwrap()
        };
        let rich = page(
            "rich",
            json!([
                { "id": "a", "type": "heading", "level": 1, "text": "Shed" },
                { "id": "b", "type": "numbered", "text": "Measure" },
                { "id": "c", "type": "numbered", "level": 1, "text": "Twice" },
                { "id": "d", "type": "numbered", "text": "Cut" },
                { "id": "e", "type": "code", "text": "x" },
                { "id": "f", "type": "todo", "text": "Sweep" },
                { "id": "g", "type": "heading", "level": 2, "text": "After" },
            ]),
        );
        let found: Vec<_> = parts(&rich)
            .into_iter()
            .map(|p| (p.block, p.indent, p.markdown))
            .collect();
        let part = |block, indent, markdown: &str| (block, indent, markdown.to_owned());
        assert_eq!(
            found,
            [
                part(Some(1), 0, "1. Measure"),
                part(Some(2), 2, "1. Twice"),
                part(Some(3), 0, "2. Cut"),
                part(None, 0, "```\nx\n```"),
                part(Some(5), 0, "- [ ] Sweep"),
                part(Some(6), 0, "## After"),
            ]
        );
        let simple = page(
            "simple",
            json!([
                { "id": "a", "text": "# Shed" },
                { "id": "b", "text": "- [ ] Sweep" },
                { "id": "c", "text": "- one\n- two" },
                { "id": "d", "text": "| A |\n| --- |" },
            ]),
        );
        let found: Vec<_> = parts(&simple).into_iter().map(|p| p.block).collect();
        assert_eq!(found, [None, Some(2), None]);

        // Words added at the end leave the formatting before them alone.
        let marked: api::Block = serde_json::from_value(json!({
            "id": "a", "rev": 2, "type": "heading", "level": 2, "text": "Red shed",
            "marks": [{ "from": 0, "to": 3, "type": "color", "color": "#e05252" }],
        }))
        .unwrap();
        let mut edit = block_editor(Some(&marked), true);
        assert_eq!(content(&typed(&edit, true)[0]), content(&marked));
        edit.insert(" two");
        let mut expected = content(&marked);
        expected["text"] = "Red shed two".into();
        assert_eq!(content(&typed(&edit, true)[0]), expected);
        for rich in [true, false] {
            let mut edit = block_editor(None, rich);
            assert!(typed(&edit, rich).is_empty());
            edit.insert("New");
            assert_eq!(typed(&edit, rich)[0].text, "New");
        }
    }

    /// The phone tells the server which to-do it means by its place among
    /// them, so an empty one, which the server leaves out, mustn't count.
    #[test]
    fn a_pages_tasks_are_counted_as_the_server_counts_them() {
        let page: api::Page = serde_json::from_value(serde_json::json!({
            "id": "pg", "path": "shed", "title": "Shed", "updatedAt": "", "format": "rich",
            "blocks": [
                { "id": "a", "type": "heading", "level": 1, "text": "Shed" },
                { "id": "b", "type": "todo", "text": "Buy [x] timber" },
                { "id": "c", "type": "todo", "text": "Oak", "level": 1, "checked": true },
                { "id": "d", "type": "todo", "text": "" },
                { "id": "e", "type": "code", "text": "- [ ] not one" },
                { "id": "f", "type": "markdown", "text": "1. [ ] Paint\n2. [x] Hang door" },
                { "id": "g", "type": "todo", "text": "Sweep" },
            ],
        }))
        .unwrap();
        let parts: Vec<String> = parts(&page).into_iter().map(|p| p.markdown).collect();
        let source = parts.join("\n\n");
        assert!(!source.contains("# Shed"));
        let found: Vec<&str> = tasks(&source)
            .into_iter()
            .map(|at| source[at..].lines().next().unwrap())
            .collect();
        assert_eq!(found.len(), 5, "{found:?} in {source}");
        assert!(found[0].starts_with("[ ] Buy") && found[4] == "[ ] Sweep");
        assert_eq!(found[1..4], ["[x] Oak", "[ ] Paint", "[x] Hang door"]);
    }
}

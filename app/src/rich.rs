//! Simple pages in the rich editor. A page's Markdown blocks convert to a
//! `TextEdit`'s paragraphs (one per line, with a `Block` kind and inline
//! marks) and back, and the difference between a run's blocks before and
//! after editing becomes block edits for the server.
//!
//! Only what Markdown can say is editable this way: headings, paragraphs,
//! bullet and numbered lists, quotes, code blocks without a language, rules,
//! bold, italic, strikethrough, inline code and links. A block holding
//! anything else (an image, a table, a list item with two paragraphs…)
//! doesn't convert, and the page shows it as an object instead.
//!
//! Writing produces one canonical form, so a block counts as changed only
//! when its canonical Markdown changes, not when the server's text was
//! written differently (`* a` and `- a`).

use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use rune::{Block, MAX_LIST_LEVEL, Mark, MarkRange, TextEdit};

use crate::api;

/// A `TextEdit`'s content: one line per paragraph.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Doc {
    pub text: String,
    pub marks: Vec<MarkRange>,
    pub blocks: Vec<Block>,
    /// Lines (after the first) that continue the paragraph above.
    pub soft: Vec<u32>,
}

impl Doc {
    pub fn of(edit: &TextEdit) -> Doc {
        Doc {
            text: edit.text.clone(),
            marks: edit.marks().to_vec(),
            blocks: edit.blocks().to_vec(),
            soft: edit.soft_breaks().to_vec(),
        }
    }

    /// An editor for this content that offers only Markdown's formatting.
    pub fn editor(&self) -> TextEdit {
        let mut edit =
            TextEdit::from_parts(self.text.clone(), self.marks.clone(), self.blocks.clone())
                .with_soft_breaks(self.soft.clone())
                .allow_marks([
                    Mark::Bold,
                    Mark::Italic,
                    Mark::Strike,
                    Mark::Code,
                    Mark::Link(String::new()),
                ])
                .allow_blocks(ALLOWED_BLOCKS);
        crate::outline::link_addresses(&mut edit);
        edit
    }

    /// `other`'s lines after this one's.
    fn append(&mut self, other: &Doc) {
        let offset = if self.blocks.is_empty() {
            0
        } else {
            self.text.push('\n');
            self.text.len()
        };
        let lines = self.blocks.len() as u32;
        self.text.push_str(&other.text);
        self.marks.extend(
            other
                .marks
                .iter()
                .map(|m| MarkRange::new(m.start + offset..m.end + offset, m.mark.clone())),
        );
        self.blocks.extend(&other.blocks);
        self.soft.extend(other.soft.iter().map(|l| l + lines));
    }

    fn new_line(&mut self, block: Block, soft: bool) {
        if !self.blocks.is_empty() {
            self.text.push('\n');
            if soft {
                self.soft.push(self.blocks.len() as u32);
            }
        }
        self.blocks.push(block);
    }

    fn push(&mut self, text: &str, marks: &[Mark]) {
        let start = self.text.len();
        self.text.push_str(text);
        for mark in marks {
            match self
                .marks
                .iter_mut()
                .find(|m| m.end == start && &m.mark == mark)
            {
                Some(m) => m.end = self.text.len(),
                None => self
                    .marks
                    .push(MarkRange::new(start..self.text.len(), mark.clone())),
            }
        }
    }
}

pub const ALLOWED_BLOCKS: [Block; 11] = [
    Block::Heading(1),
    Block::Heading(2),
    Block::Heading(3),
    Block::Heading(4),
    Block::Heading(5),
    Block::Heading(6),
    Block::Bullet(0),
    Block::Numbered(0),
    Block::Quote,
    Block::Code,
    Block::Rule,
];

/// Reads one block's Markdown, or `None` when it holds something the editor
/// can't show faithfully.
pub fn parse(markdown: &str) -> Option<Doc> {
    let options =
        Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS;
    let mut doc = Doc::default();
    let mut marks: Vec<Mark> = Vec::new();
    // Open lists (numbered or not), and whether each open item has had its
    // paragraph yet.
    let mut lists: Vec<bool> = Vec::new();
    let mut items: Vec<bool> = Vec::new();
    let mut quote = false;
    let mut code: Option<String> = None;
    // Whether inline content may go on the current line.
    let mut open = false;
    for event in Parser::new_ext(markdown, options) {
        match event {
            Event::Start(Tag::Paragraph) => {
                if let Some(had) = items.last_mut() {
                    // A list item's one paragraph (a loose list) stays on its line.
                    if *had || !open {
                        return None;
                    }
                    *had = true;
                } else if quote {
                    doc.new_line(Block::Quote, false);
                    open = true;
                } else {
                    doc.new_line(Block::Paragraph, false);
                    open = true;
                }
            }
            Event::Start(Tag::Heading { level, .. }) => {
                if quote || !lists.is_empty() {
                    return None;
                }
                doc.new_line(Block::Heading(level as u8), false);
                open = true;
            }
            Event::Start(Tag::BlockQuote(kind)) => {
                if kind.is_some() || quote || !lists.is_empty() {
                    return None;
                }
                quote = true;
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                if quote || !lists.is_empty() {
                    return None;
                }
                if let CodeBlockKind::Fenced(lang) = &kind
                    && !lang.is_empty()
                {
                    return None;
                }
                code = Some(String::new());
            }
            Event::Start(Tag::List(start)) => {
                if quote || start.is_some_and(|n| n != 1) || lists.len() > MAX_LIST_LEVEL as usize {
                    return None;
                }
                lists.push(start.is_some());
            }
            Event::Start(Tag::Item) => {
                let level = lists.len() as u8 - 1;
                let block = if *lists.last()? {
                    Block::Numbered(level)
                } else {
                    Block::Bullet(level)
                };
                doc.new_line(block, false);
                items.push(false);
                open = true;
            }
            Event::Start(Tag::Strong) => marks.push(Mark::Bold),
            Event::Start(Tag::Emphasis) => marks.push(Mark::Italic),
            Event::Start(Tag::Strikethrough) => marks.push(Mark::Strike),
            Event::Start(Tag::Link {
                dest_url, title, ..
            }) => {
                if !title.is_empty() || dest_url.is_empty() {
                    return None;
                }
                marks.push(Mark::Link(dest_url.into_string()));
            }
            Event::End(
                TagEnd::Strong | TagEnd::Emphasis | TagEnd::Strikethrough | TagEnd::Link,
            ) => {
                marks.pop();
            }
            Event::End(TagEnd::Paragraph | TagEnd::Heading(_)) => {
                if items.is_empty() {
                    open = false;
                }
            }
            Event::End(TagEnd::Item) => {
                items.pop();
                open = false;
            }
            Event::End(TagEnd::List(_)) => {
                lists.pop();
                open = false;
            }
            Event::End(TagEnd::BlockQuote(_)) => quote = false,
            Event::End(TagEnd::CodeBlock) => {
                let mut text = code.take()?;
                if text.ends_with('\n') {
                    text.pop();
                }
                for line in text.split('\n') {
                    doc.new_line(Block::Code, false);
                    doc.push(line, &[]);
                }
            }
            Event::Text(text) => match &mut code {
                Some(code) => code.push_str(&text),
                None if open && !text.contains('\n') => doc.push(&text, &marks),
                None => return None,
            },
            Event::Code(text) if open => {
                let mut with = marks.clone();
                with.push(Mark::Code);
                doc.push(&text, &with);
            }
            Event::SoftBreak if open => {
                let block = *doc.blocks.last()?;
                doc.new_line(block, true);
            }
            Event::Rule => {
                if quote || !lists.is_empty() {
                    return None;
                }
                doc.new_line(Block::Rule, false);
            }
            // Images, HTML, tables, task lists, hard breaks, and inline
            // content where it can't go.
            _ => return None,
        }
    }
    (!doc.blocks.is_empty()).then_some(doc)
}

/// One Markdown block written from a run of lines.
#[derive(Clone, Debug, PartialEq)]
pub struct Group {
    pub text: String,
    pub lines: Range<usize>,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Paragraph,
    List { numbered: bool },
    Quote,
    Code,
}

/// Writes a run's lines as canonical Markdown blocks. Empty paragraphs
/// separate blocks; empty list items, quote lines and headings are dropped.
pub fn groups(doc: &Doc) -> Vec<Group> {
    let mut out: Vec<Group> = Vec::new();
    // The group being written, its kind, and its open lists: for each level,
    // (numbered, count, the item's content column).
    let mut current: Option<(Kind, Group)> = None;
    let mut lists: Vec<(bool, usize, usize)> = Vec::new();
    let close = |current: &mut Option<(Kind, Group)>, out: &mut Vec<Group>| {
        if let Some((kind, mut group)) = current.take() {
            if kind == Kind::Code {
                let fence = "`".repeat(longest_run(&group.text, '`').max(2) + 1);
                group.text = format!("{fence}\n{}\n{fence}", group.text);
            }
            out.push(group);
        }
    };
    let mut start = 0;
    for (i, line) in doc.text.split('\n').enumerate() {
        let range = start..start + line.len();
        start = range.end + 1;
        let block = doc.blocks.get(i).copied().unwrap_or(Block::Paragraph);
        let soft = i > 0
            && doc.soft.contains(&(i as u32))
            && current.as_ref().is_some_and(|(kind, g)| {
                g.lines.end == i
                    && match (kind, block) {
                        (Kind::Paragraph, Block::Paragraph) | (Kind::Quote, Block::Quote) => true,
                        (Kind::List { .. }, Block::Bullet(l) | Block::Numbered(l)) => {
                            doc.blocks.get(i - 1) == Some(&block) && lists.len() > l as usize
                        }
                        _ => false,
                    }
            });
        let heading = matches!(block, Block::Heading(_));
        let inline = inline(&doc.text[range.clone()], range.clone(), &doc.marks, heading);
        let extend = |current: &mut Option<(Kind, Group)>, text: &str| {
            if let Some((_, g)) = current {
                g.text.push_str(text);
                g.lines.end = i + 1;
            }
        };
        if inline.is_empty() && !matches!(block, Block::Code | Block::Rule) {
            if block == Block::Paragraph && !soft {
                close(&mut current, &mut out);
            }
            continue;
        }
        let new = |kind, text: String| {
            Some((
                kind,
                Group {
                    text,
                    lines: i..i + 1,
                },
            ))
        };
        match block {
            Block::Paragraph if soft => extend(&mut current, &format!("\n{inline}")),
            Block::Paragraph => {
                close(&mut current, &mut out);
                current = new(Kind::Paragraph, inline);
            }
            Block::Heading(level) => {
                close(&mut current, &mut out);
                let hashes = "#".repeat(level.clamp(1, 6) as usize);
                current = new(Kind::Paragraph, format!("{hashes} {inline}"));
                close(&mut current, &mut out);
            }
            Block::Rule => {
                close(&mut current, &mut out);
                out.push(Group {
                    text: "---".into(),
                    lines: i..i + 1,
                });
            }
            Block::Bullet(level) | Block::Numbered(level) => {
                let numbered = matches!(block, Block::Numbered(_));
                if soft {
                    let column = lists[level as usize].2;
                    extend(&mut current, &format!("\n{}{inline}", " ".repeat(column)));
                    continue;
                }
                let continues = matches!(current, Some((Kind::List { numbered: n }, _))
                    if level > 0 || n == numbered);
                if !continues {
                    close(&mut current, &mut out);
                    lists.clear();
                }
                // A level deeper than the one above it nests one deeper only.
                let level = (level as usize).min(lists.len());
                lists.truncate(level + 1);
                let count = match lists.get(level) {
                    Some(&(n, count, _)) if n == numbered => count + 1,
                    _ => 1,
                };
                let indent = if level == 0 { 0 } else { lists[level - 1].2 };
                let marker = if numbered {
                    format!("{count}. ")
                } else {
                    "- ".into()
                };
                lists.truncate(level);
                lists.push((numbered, count, indent + marker.len()));
                let item = format!("{}{marker}{inline}", " ".repeat(indent));
                if continues {
                    extend(&mut current, &format!("\n{item}"));
                } else {
                    current = new(Kind::List { numbered }, item);
                }
            }
            Block::Quote => {
                if matches!(current, Some((Kind::Quote, _))) {
                    let gap = if soft { "\n> " } else { "\n>\n> " };
                    extend(&mut current, &format!("{gap}{inline}"));
                } else {
                    close(&mut current, &mut out);
                    current = new(Kind::Quote, format!("> {inline}"));
                }
            }
            Block::Code => {
                let raw = &doc.text[range];
                if matches!(current, Some((Kind::Code, _))) {
                    extend(&mut current, &format!("\n{raw}"));
                } else {
                    close(&mut current, &mut out);
                    current = new(Kind::Code, raw.to_string());
                }
            }
        }
    }
    close(&mut current, &mut out);
    out
}

fn longest_run(text: &str, c: char) -> usize {
    let (mut best, mut run) = (0, 0);
    for ch in text.chars() {
        run = if ch == c { run + 1 } else { 0 };
        best = best.max(run);
    }
    best
}

/// The inline marks a character carries.
#[derive(Clone, Default, PartialEq)]
struct Set {
    bold: bool,
    italic: bool,
    strike: bool,
    code: bool,
    link: Option<String>,
}

#[derive(Clone, PartialEq)]
enum Delim {
    Link(String),
    Bold,
    Italic,
    Strike,
}

impl Set {
    fn has(&self, d: &Delim) -> bool {
        match d {
            Delim::Link(url) => self.link.as_ref() == Some(url),
            Delim::Bold => self.bold,
            Delim::Italic => self.italic,
            Delim::Strike => self.strike,
        }
    }
    fn delims(&self) -> Vec<Delim> {
        let mut out = Vec::new();
        if let Some(url) = &self.link {
            out.push(Delim::Link(url.clone()));
        }
        for (on, d) in [
            (self.bold, Delim::Bold),
            (self.italic, Delim::Italic),
            (self.strike, Delim::Strike),
        ] {
            if on {
                out.push(d);
            }
        }
        out
    }
}

/// A delimiter's opening text; `alt` writes emphasis with underscores.
fn opener(d: &Delim, alt: bool) -> &'static str {
    match d {
        Delim::Link(_) => "[",
        Delim::Bold if alt => "__",
        Delim::Bold => "**",
        Delim::Italic if alt => "_",
        Delim::Italic => "*",
        Delim::Strike => "~~",
    }
}

fn closer(d: &Delim, alt: bool) -> String {
    match d {
        Delim::Link(url) => {
            let url = url
                .replace('<', "%3C")
                .replace('>', "%3E")
                .replace('\n', "");
            if url
                .chars()
                .any(|c| c.is_whitespace() || c == '(' || c == ')')
            {
                format!("](<{url}>)")
            } else {
                format!("]({url})")
            }
        }
        d => opener(d, alt).into(),
    }
}

/// One line's text and marks as Markdown inline content.
fn inline(text: &str, range: Range<usize>, marks: &[MarkRange], heading: bool) -> String {
    let mut chars: Vec<(usize, char, Set)> = text
        .char_indices()
        .map(|(i, c)| (i, c, set_at(marks, range.start + i)))
        .collect();
    // Markdown drops a line's outer whitespace.
    while chars.last().is_some_and(|c| c.1.is_whitespace()) {
        chars.pop();
    }
    let lead = chars.iter().take_while(|c| c.1.is_whitespace()).count();
    chars.drain(..lead);
    // Emphasis can't start or end on whitespace (`**a **` isn't bold), so it
    // stops short of it.
    let flags: [fn(&mut Set) -> &mut bool; 3] =
        [|s| &mut s.bold, |s| &mut s.italic, |s| &mut s.strike];
    for flag in flags {
        let mut i = 0;
        while i < chars.len() {
            if !*flag(&mut chars[i].2) {
                i += 1;
                continue;
            }
            let mut end = i;
            while end < chars.len() && *flag(&mut chars[end].2) {
                end += 1;
            }
            let lead = chars[i..end]
                .iter()
                .take_while(|c| c.1.is_whitespace())
                .count();
            let trail = chars[i..end]
                .iter()
                .rev()
                .take_while(|c| c.1.is_whitespace())
                .count();
            for j in (i..i + lead).chain(end - trail..end) {
                *flag(&mut chars[j].2) = false;
            }
            i = end;
        }
    }
    let out = write(&chars, heading);
    if reads_back(&out, &chars) {
        return out;
    }
    // Markdown can't say every mix of emphasis inside a word
    // (`**~~a~~**bcd` doesn't close), so such a word's emphasis covers the
    // whole word instead.
    let mut start = 0;
    while start < chars.len() {
        let end = start
            + chars[start..]
                .iter()
                .take_while(|c| !c.1.is_whitespace())
                .count();
        let any = |f: fn(&Set) -> bool| chars[start..end].iter().any(|c| f(&c.2));
        let (bold, italic, strike) = (any(|s| s.bold), any(|s| s.italic), any(|s| s.strike));
        for c in &mut chars[start..end] {
            c.2.bold = bold;
            c.2.italic = italic;
            c.2.strike = strike;
        }
        start = end + 1;
    }
    write(&chars, heading)
}

/// Whether inline Markdown reads back as these characters and marks.
fn reads_back(markdown: &str, chars: &[(usize, char, Set)]) -> bool {
    let Some(doc) = parse(markdown) else {
        return chars.is_empty();
    };
    doc.blocks.len() == 1
        && doc.text.chars().eq(chars.iter().map(|c| c.1))
        && doc
            .text
            .char_indices()
            .zip(chars)
            .all(|((at, _), c)| set_at(&doc.marks, at) == c.2)
}

/// The marks on the character at byte `at`.
fn set_at(marks: &[MarkRange], at: usize) -> Set {
    let mut set = Set::default();
    for m in marks.iter().filter(|m| m.start <= at && at < m.end) {
        match &m.mark {
            Mark::Bold => set.bold = true,
            Mark::Italic => set.italic = true,
            Mark::Strike => set.strike = true,
            Mark::Code => set.code = true,
            Mark::Link(url) => set.link = crate::outline::own_link(url).map(String::from),
            _ => {}
        }
    }
    set
}

/// Characters with their marks as Markdown inline content.
fn write(chars: &[(usize, char, Set)], heading: bool) -> String {
    let mut out = String::new();
    // Open delimiters, and whether each is written with underscores.
    let mut stack: Vec<(Delim, bool)> = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        let set = chars[i].2.clone();
        // Close what this character doesn't carry, and everything opened inside it.
        if let Some(at) = stack.iter().position(|(d, _)| !set.has(d)) {
            while stack.len() > at {
                let (d, alt) = stack.pop().unwrap();
                out.push_str(&closer(&d, alt));
            }
        }
        // Open the rest, the longest-lasting outermost.
        let mut missing: Vec<(usize, Delim)> = set
            .delims()
            .into_iter()
            .filter(|d| !stack.iter().any(|(open, _)| open == d))
            .map(|d| {
                let len = chars[i..].iter().take_while(|c| c.2.has(&d)).count();
                (len, d)
            })
            .collect();
        missing.sort_by(|a, b| b.0.cmp(&a.0));
        for (len, d) in missing {
            // `*` straight after `*` would read as one run (`**a*b****c*`),
            // so emphasis opens with underscores there, where they can close:
            // not before a letter or digit.
            let alt = matches!(d, Delim::Bold | Delim::Italic)
                && out.ends_with('*')
                && chars.get(i + len).is_none_or(|c| !c.1.is_alphanumeric());
            out.push_str(opener(&d, alt));
            stack.push((d, alt));
        }
        if set.code {
            let end = i + chars[i..].iter().take_while(|c| c.2 == set).count();
            let code: String = chars[i..end].iter().map(|c| c.1).collect();
            let fence = "`".repeat(longest_run(&code, '`') + 1);
            let pad = code.starts_with('`')
                || code.ends_with('`')
                || (code.starts_with(' ') && code.ends_with(' ') && !code.trim().is_empty());
            let space = if pad { " " } else { "" };
            out.push_str(&format!("{fence}{space}{code}{space}{fence}"));
            i = end;
            continue;
        }
        let c = chars[i].1;
        let prev = i.checked_sub(1).map(|j| chars[j].1);
        let next = chars.get(i + 1).map(|c| c.1);
        let alnum = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
        let escape = match c {
            '\\' | '`' | '*' | '[' | ']' | '~' | '<' | '|' => true,
            '_' => !(alnum(prev) && alnum(next)),
            '&' => next.is_some_and(|n| n.is_alphanumeric() || n == '#'),
            '#' => i == 0 || heading,
            '>' | '-' | '+' | '=' => i == 0,
            '.' | ')' => {
                // `1. ` at a line's start would start a list.
                chars[..i].iter().all(|c| c.1.is_ascii_digit())
                    && i > 0
                    && next.is_none_or(char::is_whitespace)
            }
            _ => false,
        };
        if escape {
            out.push('\\');
        }
        out.push(c);
        i += 1;
    }
    while let Some((d, alt)) = stack.pop() {
        out.push_str(&closer(&d, alt));
    }
    out
}

/// A block's canonical Markdown, when the editor can edit it: it parses,
/// writes as one block, and reads back the same.
pub fn canonical(markdown: &str) -> Option<String> {
    let groups = groups(&parse(markdown)?);
    let [group] = groups.as_slice() else {
        return None;
    };
    let again = groups_of(&group.text)?;
    (again == [group.text.clone()]).then(|| group.text.clone())
}

fn groups_of(markdown: &str) -> Option<Vec<String>> {
    Some(
        groups(&parse(markdown)?)
            .into_iter()
            .map(|g| g.text)
            .collect(),
    )
}

/// Whether two blocks, side by side in one editor, still write as two
/// (two lists of the same kind would merge into one).
pub fn stay_apart(a: &str, b: &str) -> bool {
    let (Some(mut doc), Some(next)) = (parse(a), parse(b)) else {
        return false;
    };
    doc.append(&next);
    groups(&doc).into_iter().map(|g| g.text).collect::<Vec<_>>() == [a, b]
}

/// A run's lines, from its blocks' canonical Markdown.
pub fn doc_of(canon: &[String]) -> Doc {
    let mut doc = Doc::default();
    for text in canon {
        if let Some(next) = parse(text) {
            doc.append(&next);
        }
    }
    doc
}

/// A block on the server: its ID, its text there, and its canonical form.
#[derive(Clone, Debug, PartialEq)]
pub struct Base {
    pub id: String,
    pub text: String,
    pub canon: String,
    /// The block's revision on a rich page; 0 on a simple one.
    pub rev: u64,
}

/// The edits that turn `base` into `new`: blocks that read the same keep
/// their IDs, changed ones are replaced in place, and the rest are deleted
/// or inserted. Replacements and deletions carry the text they were based
/// on, so the server refuses them if someone else changed the block.
/// `anchor` is the block before the run (`None`: the page's start).
pub fn diff(base: &[Base], new: &[String], anchor: Option<&str>) -> Vec<api::Edit> {
    let prefix = base
        .iter()
        .zip(new)
        .take_while(|(b, n)| &b.canon == *n)
        .count();
    let suffix = base[prefix..]
        .iter()
        .rev()
        .zip(new[prefix..].iter().rev())
        .take_while(|(b, n)| &b.canon == *n)
        .count();
    let old = &base[prefix..base.len() - suffix];
    let added = &new[prefix..new.len() - suffix];
    let paired = old.len().min(added.len());
    let mut edits = Vec::new();
    for (b, text) in old.iter().zip(added) {
        edits.push(api::Edit::Replace {
            block: b.id.clone(),
            text: text.clone(),
            expect: b.text.clone(),
        });
    }
    for b in &old[paired..] {
        edits.push(api::Edit::Delete {
            block: b.id.clone(),
            expect: b.text.clone(),
        });
    }
    if added.len() > paired {
        let after = if paired > 0 {
            Some(old[paired - 1].id.clone())
        } else if prefix > 0 {
            Some(base[prefix - 1].id.clone())
        } else {
            anchor.map(String::from)
        };
        edits.push(api::Edit::Insert {
            id: None,
            after,
            text: added[paired..].join("\n\n"),
        });
    }
    edits
}

/// Turns Markdown typed at a paragraph's start into its formatting: `# `,
/// `## `, `### `, `- `, `* `, `1. `, `> `, ` ``` ` and `---`.
pub fn shortcuts(edit: &mut TextEdit) {
    let (a, b) = edit.range();
    if a != b {
        return;
    }
    let line = edit.line_of_byte(a);
    if edit.soft_breaks().contains(&(line as u32))
        || edit.blocks().get(line).copied().unwrap_or(Block::Paragraph) != Block::Paragraph
    {
        return;
    }
    let start = edit.line_range(line).start;
    let block = match &edit.text[start..a] {
        "# " => Block::Heading(1),
        "## " => Block::Heading(2),
        "### " => Block::Heading(3),
        "- " | "* " => Block::Bullet(0),
        "1. " => Block::Numbered(0),
        "> " => Block::Quote,
        "```" => Block::Code,
        "---" if edit.line_range(line).end == a => Block::Rule,
        _ => return,
    };
    edit.set_selection(start, a);
    edit.insert("");
    if block == Block::Rule {
        edit.insert_rule();
    } else {
        edit.set_block(block);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(text: &str, marks: Vec<MarkRange>, blocks: Vec<Block>) -> Doc {
        Doc {
            text: text.into(),
            marks,
            blocks,
            soft: vec![],
        }
    }

    fn texts(doc: &Doc) -> Vec<String> {
        groups(doc).into_iter().map(|g| g.text).collect()
    }

    /// Each character's marks, to compare what two docs say regardless of
    /// how their ranges are cut.
    fn marks_per_char(doc: &Doc) -> Vec<(char, Vec<Mark>)> {
        doc.text
            .char_indices()
            .map(|(i, c)| {
                let mut on: Vec<Mark> = doc
                    .marks
                    .iter()
                    .filter(|m| m.start <= i && i < m.end)
                    .map(|m| m.mark.clone())
                    .collect();
                on.sort_by_key(|m| format!("{m:?}"));
                on.dedup();
                (c, on)
            })
            .collect()
    }

    #[test]
    fn the_shared_fixtures_blocks_edit_richly_or_stay_objects() {
        #[derive(serde::Deserialize)]
        struct Fixture {
            blocks: Vec<api::Block>,
        }
        let fixture: Fixture =
            serde_json::from_str(include_str!("../../spec/fixtures/canonical.json")).unwrap();
        let canon: Vec<Option<String>> =
            fixture.blocks.iter().map(|b| canonical(&b.text)).collect();
        assert_eq!(
            canon,
            [
                Some("# Notes app".into()),
                Some("The first paragraph,\nwhich runs over two lines.".into()),
                // A list item with a second paragraph, a code block with a
                // language and an image don't fit the editor.
                None,
                None,
                None,
            ]
        );
        let first = parse("The first paragraph,\nwhich runs over two lines.").unwrap();
        assert_eq!(first.blocks, [Block::Paragraph; 2]);
        assert_eq!(
            first.soft,
            [1],
            "a Markdown line break continues the paragraph"
        );
    }

    #[test]
    fn marks_write_as_markdown_that_reads_back_the_same() {
        let text = "bold italic both strike code link end";
        let at = |word: &str| {
            let i = text.find(word).unwrap();
            i..i + word.len()
        };
        let span = |a: &str, b: &str| at(a).start..at(b).end;
        let marks = vec![
            // Ends on a space: Markdown can't say that, so the space drops out.
            MarkRange::new(at("bold").start..at("bold").end + 1, Mark::Bold),
            MarkRange::new(span("italic", "both"), Mark::Italic),
            MarkRange::new(at("both"), Mark::Bold),
            MarkRange::new(at("strike"), Mark::Strike),
            MarkRange::new(at("code"), Mark::Code),
            MarkRange::new(at("link"), Mark::Link("https://example.com/a b".into())),
        ];
        let d = doc(text, marks, vec![Block::Paragraph]);
        let md = texts(&d);
        assert_eq!(
            md,
            ["**bold** *italic **both*** ~~strike~~ `code` [link](<https://example.com/a b>) end"]
        );
        let back = parse(&md[0]).unwrap();
        assert_eq!(back.text, text);
        let mut expected = d.clone();
        expected.marks[0] = MarkRange::new(at("bold"), Mark::Bold);
        assert_eq!(marks_per_char(&back), marks_per_char(&expected));
    }

    #[test]
    fn overlapping_marks_survive_a_round_trip() {
        // "abc": bold over "ab", italic over "bc"; and a code span holding a backtick.
        for d in [
            doc(
                "abc",
                vec![
                    MarkRange::new(0..2, Mark::Bold),
                    MarkRange::new(1..3, Mark::Italic),
                ],
                vec![Block::Paragraph],
            ),
            // Italic then bold, touching.
            doc(
                "ab",
                vec![
                    MarkRange::new(0..1, Mark::Italic),
                    MarkRange::new(1..2, Mark::Bold),
                ],
                vec![Block::Paragraph],
            ),
            doc(
                "say a`b now",
                vec![
                    MarkRange::new(4..7, Mark::Code),
                    MarkRange::new(0..11, Mark::Bold),
                ],
                vec![Block::Paragraph],
            ),
        ] {
            let md = texts(&d);
            let back = parse(&md[0]).unwrap_or_else(|| panic!("{md:?} reads back"));
            assert_eq!(marks_per_char(&back), marks_per_char(&d), "{md:?}");
        }
    }

    #[test]
    fn every_mix_of_emphasis_over_a_word_reads_back_the_same() {
        let marks = [Mark::Bold, Mark::Italic, Mark::Strike];
        let (mut wrong, mut exact) = (Vec::new(), 0);
        // Each of the 4 characters carries any subset of the 3 marks.
        for bits in 0u32..1 << 12 {
            let mut ranges = Vec::new();
            for at in 0..4 {
                for (m, mark) in marks.iter().enumerate() {
                    if bits >> (at * 3 + m) & 1 == 1 {
                        ranges.push(MarkRange::new(at..at + 1, mark.clone()));
                    }
                }
            }
            let d = doc("abcd", ranges, vec![Block::Paragraph]);
            let md = texts(&d);
            // It reads back with every mark it had (some may widen to the
            // whole word), and writes the same again.
            let ok = parse(&md[0]).is_some_and(|back| {
                let had = marks_per_char(&d);
                let got = marks_per_char(&back);
                back.text == d.text
                    && had
                        .iter()
                        .zip(&got)
                        .all(|(h, g)| h.1.iter().all(|m| g.1.contains(m)))
                    && texts(&back) == md
            });
            if !ok {
                wrong.push(md[0].clone());
            }
            exact += usize::from(
                parse(&md[0]).is_some_and(|b| marks_per_char(&b) == marks_per_char(&d)),
            );
        }
        assert!(
            wrong.is_empty(),
            "{} of 4096 don't read back, such as {:?}",
            wrong.len(),
            &wrong[..wrong.len().min(8)]
        );
        // Widening is the exception: most mixes are said exactly.
        assert!(exact > 2048, "only {exact} of 4096 exact");
    }

    #[test]
    fn plain_text_that_looks_like_markdown_is_escaped() {
        for line in [
            "1. not a list",
            "# not a heading",
            "- not an item",
            "*not italic* and _not either_, but snake_case stays",
            "[not a link](x) <b>not html</b> a | b ~x~ \\ &amp;",
            "> not a quote",
        ] {
            let d = doc(line, vec![], vec![Block::Paragraph]);
            let md = texts(&d);
            let back = parse(&md[0]).unwrap_or_else(|| panic!("{md:?} reads back"));
            assert_eq!(back, d, "{line:?} wrote {md:?}");
        }
        assert_eq!(
            texts(&doc("snake_case", vec![], vec![Block::Paragraph])),
            ["snake_case"],
            "an underscore inside a word needs no escape"
        );
    }

    #[test]
    fn lines_group_into_blocks() {
        let d = Doc {
            text: "Title\nIntro\ncontinued\na\nb\nc\nd\n\nfn x() {}\n\nquoted\nmore\n".into(),
            marks: vec![],
            blocks: vec![
                Block::Heading(2),
                Block::Paragraph,
                Block::Paragraph,
                Block::Bullet(0),
                Block::Bullet(1),
                Block::Numbered(1),
                Block::Numbered(0),
                Block::Paragraph,
                Block::Code,
                Block::Code,
                Block::Quote,
                Block::Quote,
                Block::Rule,
            ],
            soft: vec![2],
        };
        assert_eq!(
            texts(&d),
            [
                "## Title",
                "Intro\ncontinued",
                "- a\n  - b\n  1. c",
                // A numbered item after bullets starts another list.
                "1. d",
                "```\nfn x() {}\n\n```",
                "> quoted\n>\n> more",
                "---",
            ]
        );
        for group in texts(&d) {
            assert_eq!(
                canonical(&group),
                Some(group.clone()),
                "{group:?} is stable"
            );
        }
    }

    #[test]
    fn lists_that_would_merge_stay_in_separate_editors() {
        assert!(!stay_apart("- a", "- b"));
        assert!(stay_apart("- a", "1. b"));
        assert!(stay_apart("Para", "- a"));
        assert!(stay_apart("One", "Two"));
    }

    #[test]
    fn edits_keep_unchanged_blocks_and_carry_what_they_replace() {
        let base: Vec<Base> = [("a1", "* A"), ("b2", "B"), ("c3", "C")]
            .iter()
            .map(|(id, text)| Base {
                id: id.to_string(),
                text: text.to_string(),
                canon: canonical(text).unwrap(),
                rev: 0,
            })
            .collect();
        let new = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            diff(&base, &new(&["- A", "B", "C"]), None),
            [],
            "same canonical form"
        );
        assert_eq!(
            diff(&base, &new(&["- A", "B2", "X", "Y", "C"]), None),
            [
                api::Edit::Replace {
                    block: "b2".into(),
                    text: "B2".into(),
                    expect: "B".into()
                },
                api::Edit::Insert {
                    id: None,
                    after: Some("b2".into()),
                    text: "X\n\nY".into()
                },
            ]
        );
        assert_eq!(
            diff(&base, &new(&["C"]), Some("zz")),
            [
                api::Edit::Delete {
                    block: "a1".into(),
                    expect: "* A".into()
                },
                api::Edit::Delete {
                    block: "b2".into(),
                    expect: "B".into()
                },
            ]
        );
        assert_eq!(
            diff(&[], &new(&["New"]), Some("zz")),
            [api::Edit::Insert {
                id: None,
                after: Some("zz".into()),
                text: "New".into()
            }]
        );
    }
}

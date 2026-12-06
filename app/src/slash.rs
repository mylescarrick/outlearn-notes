//! The `/` menu and the `[[` page picker. Both open from what's typed before
//! the caret, so they follow typing, Backspace and undo without state of their
//! own: `/` at a line's start or after a space lists blocks to insert, and
//! `[[` lists the Space's pages to link.

use std::ops::Range;

use rune::{Block, TextEdit};

use crate::api::PageSummary;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Trigger {
    Blocks,
    Pages,
}

/// What's asked for at the caret: the trigger, the bytes it covers (`/query`
/// or `[[query`), and the query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Query {
    pub trigger: Trigger,
    pub range: Range<usize>,
    pub text: String,
}

/// The query before a focused editor's caret, if one is open.
pub fn query(edit: &TextEdit) -> Option<Query> {
    let caret = edit.focus;
    if !edit.focused || edit.anchor != caret {
        return None;
    }
    let start = edit.text[..caret].rfind('\n').map_or(0, |i| i + 1);
    let line = edit.text[..caret].matches('\n').count();
    if edit.blocks().get(line) == Some(&Block::Code) {
        return None;
    }
    let before = &edit.text[start..caret];
    if let Some(i) = before.rfind("[[") {
        let text = &before[i + 2..];
        if !text.contains(']') && text.chars().count() <= 40 {
            return Some(Query {
                trigger: Trigger::Pages,
                range: start + i..caret,
                text: text.to_string(),
            });
        }
    }
    let i = before.rfind('/')?;
    let text = &before[i + 1..];
    // After a space, or at the line's start (or just after a pill, such as a
    // to-do's checkbox), so a path or a fraction doesn't open it.
    let after_pill = edit.pills().any(|(r, _)| r.end == start + i);
    let opens = i == 0 || before[..i].ends_with(char::is_whitespace) || after_pill;
    (opens && text.chars().count() <= 20 && !text.contains(char::is_whitespace)).then(|| Query {
        trigger: Trigger::Blocks,
        range: start + i..caret,
        text: text.to_string(),
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Block(Block),
    Todo,
    Rule,
    Image,
    Table,
    PageLink,
}

pub struct Item {
    pub key: &'static str,
    pub label: &'static str,
    /// Other words it's found by.
    words: &'static str,
    pub action: Action,
}

const ITEMS: [Item; 12] = [
    Item {
        key: "text",
        label: "Text",
        words: "paragraph plain",
        action: Action::Block(Block::Paragraph),
    },
    Item {
        key: "h1",
        label: "Heading 1",
        words: "h1 title",
        action: Action::Block(Block::Heading(1)),
    },
    Item {
        key: "h2",
        label: "Heading 2",
        words: "h2",
        action: Action::Block(Block::Heading(2)),
    },
    Item {
        key: "h3",
        label: "Heading 3",
        words: "h3",
        action: Action::Block(Block::Heading(3)),
    },
    Item {
        key: "todo",
        label: "To-do",
        words: "todo checkbox task check",
        action: Action::Todo,
    },
    Item {
        key: "bullet",
        label: "Bulleted list",
        words: "ul bullet",
        action: Action::Block(Block::Bullet(0)),
    },
    Item {
        key: "numbered",
        label: "Numbered list",
        words: "ol 1.",
        action: Action::Block(Block::Numbered(0)),
    },
    Item {
        key: "quote",
        label: "Quote",
        words: "blockquote",
        action: Action::Block(Block::Quote),
    },
    Item {
        key: "code",
        label: "Code",
        words: "pre snippet",
        action: Action::Block(Block::Code),
    },
    Item {
        key: "rule",
        label: "Divider",
        words: "rule hr line ---",
        action: Action::Rule,
    },
    Item {
        key: "image",
        label: "Image",
        words: "picture photo img",
        action: Action::Image,
    },
    Item {
        key: "table",
        label: "Table",
        words: "grid columns rows",
        action: Action::Table,
    },
];

const PAGE_LINK: Item = Item {
    key: "page",
    label: "Link to a page",
    words: "page link mention [[",
    action: Action::PageLink,
};

/// The blocks matching `q`: to-dos and tables only on rich pages, which
/// have them.
pub fn items(rich: bool, q: &str) -> Vec<&'static Item> {
    let q = q.to_lowercase();
    ITEMS
        .iter()
        .chain([&PAGE_LINK])
        .filter(|i| rich || !matches!(i.action, Action::Todo | Action::Table))
        .filter(|i| {
            q.is_empty()
                || i.label.to_lowercase().contains(&q)
                || i.words.split(' ').any(|w| w.starts_with(&q))
        })
        .collect()
}

/// The pages matching `q` by title, but `current`, at most eight.
pub fn pages<'a>(pages: &'a [PageSummary], q: &str, current: &str) -> Vec<&'a PageSummary> {
    let q = q.to_lowercase();
    pages
        .iter()
        .filter(|p| p.id != current && p.title.to_lowercase().contains(&q))
        .take(8)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at_end(text: &str) -> TextEdit {
        let mut edit = TextEdit::new(text);
        edit.set_caret(text.len());
        edit.focused = true;
        edit
    }

    #[test]
    fn slash_opens_at_a_line_start_or_after_a_space_and_brackets_anywhere() {
        let q = |t: &str| query(&at_end(t)).map(|q| (q.trigger, q.range, q.text));
        assert_eq!(q("/"), Some((Trigger::Blocks, 0..1, "".into())));
        assert_eq!(q("one\n/he"), Some((Trigger::Blocks, 4..7, "he".into())));
        assert_eq!(q("see /to"), Some((Trigger::Blocks, 4..7, "to".into())));
        // A path, a fraction or a finished query with a space doesn't open it.
        assert_eq!(q("a/b"), None);
        assert_eq!(q("1/2"), None);
        assert_eq!(q("/to do"), None);
        assert_eq!(q("see [[Pla"), Some((Trigger::Pages, 4..9, "Pla".into())));
        assert_eq!(q("see [[Plan]] and"), None);
        // Nothing opens in a code block, or with a selection.
        let mut code = at_end("/x");
        code.set_blocks(vec![Block::Code]);
        assert_eq!(query(&code), None);
        let mut sel = at_end("/x");
        sel.set_selection(0, 2);
        assert_eq!(query(&sel), None);
    }

    #[test]
    fn items_match_labels_and_other_words() {
        let keys = |rich, q| items(rich, q).iter().map(|i| i.key).collect::<Vec<_>>();
        assert_eq!(keys(true, "h2"), ["h2"]);
        assert_eq!(keys(true, "check"), ["todo"]);
        assert_eq!(keys(false, "check"), Vec::<&str>::new());
        assert_eq!(keys(true, "li"), ["bullet", "numbered", "rule", "page"]);
    }
}

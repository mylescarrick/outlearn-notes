//! Changes to a page's text made on the phone, until the server has them.
//!
//! [`plan`] puts them on a page. On the page as last read, that's what to
//! show; on the page as the server has it now, its edits are what to send. An
//! answer that was lost needs nothing special: what the server already took
//! makes no edit.
//!
//! To-dos never change this way: they have calls of their own, which leave the
//! rest of a to-do as it is.

use serde::{Deserialize, Serialize};

use crate::api::{Block, Edit, Page};
use crate::doc;

/// One block added, changed or deleted here.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub space: String,
    pub page: String,
    /// The block's ID, made here for a new one.
    pub block: String,
    /// The block before it. `None` is the top of the page.
    pub after: Option<String>,
    /// The block as the server had it, or `None` for a new one.
    pub was: Option<Block>,
    /// `None` when it's deleted.
    pub now: Option<Block>,
    /// The ID for these words as a block of their own, for when the block they
    /// were for has changed elsewhere.
    pub copy: String,
}

/// What [`plan`] found to do.
#[derive(Debug, Default, PartialEq)]
pub struct Plan {
    pub edits: Vec<Edit>,
    /// Whether a block changed elsewhere too, so the words typed here went
    /// below it, or it wasn't deleted.
    pub clashed: bool,
}

fn same(a: &Block, b: &Block, rich: bool) -> bool {
    if rich {
        doc::content(a) == doc::content(b)
    } else {
        a.text == b.text
    }
}

/// Makes the changes on `page`, and the edits that make them on the server.
pub fn plan<'a>(page: &mut Page, changes: impl IntoIterator<Item = &'a Change>) -> Plan {
    let mut plan = Plan::default();
    let rich = page.is_rich();
    for change in changes {
        let here = page.blocks.iter().position(|b| b.id == change.block);
        if let Some(i) = here
            && let Some(edits) = converted(page, change, i)
        {
            plan.edits.extend(edits);
            continue;
        }
        let at = |id: &str| page.blocks.iter().position(|b| b.id == id);
        let unchanged = |i: usize| {
            page.blocks[i].kind() != "todo"
                && match &change.was {
                    Some(was) => same(was, &page.blocks[i], rich),
                    // Made here, and sent before.
                    None => true,
                }
        };
        let Some(now) = &change.now else {
            match here {
                Some(i) if unchanged(i) => {
                    plan.edits.push(delete(&page.blocks[i], rich));
                    page.blocks.remove(i);
                }
                Some(_) => plan.clashed = true,
                None => {}
            }
            continue;
        };
        if let Some(i) = here {
            if same(now, &page.blocks[i], rich) {
                continue;
            }
            if unchanged(i) && fits(now, rich) {
                plan.edits.push(replace(&page.blocks[i], now, rich));
                let mut now = now.clone();
                now.id = change.block.clone();
                page.blocks[i] = now;
                continue;
            }
        }
        // A new block, or words whose own block isn't as it was.
        let id = match (&change.was, here) {
            (None, None) => &change.block,
            _ => {
                plan.clashed = true;
                &change.copy
            }
        };
        if at(id).is_some() {
            continue;
        }
        let before = here.or_else(|| change.after.as_deref().and_then(at));
        let i = match (before, &change.after) {
            // A simple page's list is one block; made rich, it's one an item,
            // and what came after the list still does.
            (Some(i), _) if here.is_none() && rich && !fits(now, rich) => {
                let list = |b: &Block| matches!(b.kind(), "bullet" | "numbered" | "todo");
                let items = page.blocks[i + 1..].iter().take_while(|b| list(b)).count();
                i + 1 + if list(&page.blocks[i]) { items } else { 0 }
            }
            (Some(i), _) => i + 1,
            (None, None) => 0,
            // The one it followed has gone.
            (None, Some(_)) => page.blocks.len(),
        };
        let after = i.checked_sub(1).map(|i| page.blocks[i].id.clone());
        let (edit, block) = insert(page, id, after, now);
        plan.edits.push(edit);
        page.blocks.insert(i, block);
    }
    plan
}

/// Changes a simple page's block on the page since made rich, where it's a
/// block for each paragraph or list item, the first at `i`. `None` unless
/// that's what happened and they're as they were.
fn converted(page: &mut Page, change: &Change, i: usize) -> Option<Vec<Edit>> {
    let was = change.was.as_ref()?;
    if !page.is_rich() || fits(was, true) {
        return None;
    }
    let was = doc::as_rich(&was.text)?;
    let now = match &change.now {
        Some(now) => doc::as_rich(&now.text)?,
        None => Vec::new(),
    };
    let reads = |blocks: &[Block]| {
        let there = page.blocks.get(i..i + blocks.len());
        there.is_some_and(|there| there.iter().zip(blocks).all(|(a, b)| same(a, b, true)))
    };
    // Sent before, and the answer was lost.
    if !now.is_empty() && reads(&now) {
        return Some(Vec::new());
    }
    if !reads(&was) {
        return None;
    }
    let mut edits = Vec::new();
    let kept = was.len().min(now.len());
    for (there, now) in page.blocks[i..].iter_mut().zip(&now[..kept]) {
        if !same(there, now, true) {
            edits.push(replace(there, now, true));
            *there = Block {
                id: there.id.clone(),
                ..now.clone()
            };
        }
    }
    for gone in page.blocks.drain(i + kept..i + was.len()) {
        edits.push(delete(&gone, true));
    }
    for (n, new) in now[kept..].iter().enumerate() {
        let at = i + kept + n;
        let after = at.checked_sub(1).map(|at| page.blocks[at].id.clone());
        // The same each time, as the page is drawn from this too.
        let id = match n {
            0 => change.copy.clone(),
            n => format!("{}{n:03}", &change.copy[..change.copy.len() - 3]),
        };
        let (edit, block) = insert(page, &id, after, new);
        edits.push(edit);
        page.blocks.insert(at, block);
    }
    Some(edits)
}

/// Whether a block is written as the page's are. One isn't if the page has
/// been converted since.
fn fits(block: &Block, rich: bool) -> bool {
    block.kind().is_empty() != rich
}

fn insert(page: &Page, id: &str, after: Option<String>, now: &Block) -> (Edit, Block) {
    let rich = page.is_rich();
    let mut block = now.clone();
    block.id = id.to_owned();
    let id = Some(id.to_owned());
    if rich && fits(now, rich) {
        let values = vec![doc::content(now)];
        return (Edit::InsertBlocks { id, after, values }, block);
    }
    if !fits(now, rich) {
        // Markdown goes on either kind of page.
        block.rest.clear();
        if rich {
            block.rest.insert("type".into(), "markdown".into());
        } else {
            let mut alone = doc::with_blocks(page, std::slice::from_ref(now));
            alone.format = "rich".into();
            block.text = doc::markdown(&alone);
        }
    }
    let text = block.text.clone();
    (Edit::Insert { id, after, text }, block)
}

fn replace(old: &Block, now: &Block, rich: bool) -> Edit {
    let block = old.id.clone();
    if rich {
        Edit::ReplaceBlock {
            block,
            value: doc::content(now),
            rev: old.rev(),
        }
    } else {
        Edit::Replace {
            block,
            text: now.text.clone(),
            expect: old.text.clone(),
        }
    }
}

fn delete(old: &Block, rich: bool) -> Edit {
    let block = old.id.clone();
    if rich {
        Edit::DeleteBlock {
            block,
            rev: old.rev(),
        }
    } else {
        Edit::Delete {
            block,
            expect: old.text.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn block(rich: bool, id: &str, text: &str, rev: u64) -> Block {
        let value = if rich {
            json!({ "id": id, "type": "paragraph", "text": text, "rev": rev })
        } else {
            json!({ "id": id, "text": text })
        };
        serde_json::from_value(value).unwrap()
    }

    fn page(rich: bool, blocks: &[(&str, &str, u64)]) -> Page {
        let blocks: Vec<Block> = blocks
            .iter()
            .map(|(id, text, rev)| block(rich, id, text, *rev))
            .collect();
        serde_json::from_value(json!({
            "id": "pg", "path": "p", "title": "P", "updatedAt": "",
            "format": if rich { "rich" } else { "simple" }, "blocks": blocks,
        }))
        .unwrap()
    }

    fn change(was: Option<Block>, now: Option<Block>, id: &str, after: Option<&str>) -> Change {
        Change {
            space: "sp".into(),
            page: "pg".into(),
            block: id.into(),
            after: after.map(String::from),
            was,
            now,
            copy: format!("copy-{id}"),
        }
    }

    fn texts(page: &Page) -> Vec<&str> {
        page.blocks.iter().map(|b| &*b.text).collect()
    }

    /// Edits a, deletes b, and adds two in a row after c.
    fn changes(rich: bool) -> Vec<Change> {
        let b = |id, text, rev| Some(block(rich, id, text, rev));
        vec![
            change(b("a", "One", 3), b("a", "One!", 3), "a", None),
            change(b("b", "Two", 1), None, "b", Some("a")),
            change(None, b("new1", "Four", 0), "new1", Some("c")),
            change(None, b("new2", "Five", 0), "new2", Some("new1")),
        ]
    }

    const START: [(&str, &str, u64); 4] = [
        ("a", "One", 3),
        ("b", "Two", 1),
        ("c", "Three", 1),
        ("d", "Last", 1),
    ];

    #[test]
    fn changes_show_on_the_page_and_sending_them_again_does_nothing() {
        for rich in [true, false] {
            let mut shown = page(rich, &START);
            let first = plan(&mut shown, &changes(rich));
            assert_eq!(texts(&shown), ["One!", "Three", "Four", "Five", "Last"]);
            assert_eq!((first.edits.len(), first.clashed), (4, false));
            let sent = serde_json::to_value(&first.edits).unwrap();
            assert_eq!(sent[2]["id"], "new1");
            assert_eq!(sent[3]["after"], "new1");
            let based_on = if rich {
                &sent[0]["rev"]
            } else {
                &sent[0]["expect"]
            };
            assert_eq!(*based_on, if rich { json!(3) } else { json!("One") });
            // The server took them, but its answer was lost.
            assert_eq!(plan(&mut shown, &changes(rich)), Plan::default());
        }
    }

    #[test]
    fn what_changed_elsewhere_is_kept_with_what_was_typed_below_it() {
        for rich in [true, false] {
            // a was changed there, b too, and c has gone.
            let there = [("a", "Uno", 4), ("b", "Dos", 2), ("d", "Last", 1)];
            let mut now = page(rich, &there);
            let first = plan(&mut now, &changes(rich));
            assert!(first.clashed);
            assert_eq!(texts(&now), ["Uno", "One!", "Dos", "Last", "Four", "Five"]);
            assert_eq!(plan(&mut now, &changes(rich)).edits, []);

            // One changed here and deleted there comes back where it was.
            let edited = &changes(rich)[..1];
            let mut now = page(rich, &START[1..]);
            plan(&mut now, edited);
            assert_eq!(texts(&now), ["One!", "Two", "Three", "Last"]);
        }
    }

    #[test]
    fn a_list_changed_before_its_page_was_made_rich_isnt_doubled() {
        let list = |text| Some(block(false, "a", text, 0));
        let item =
            |id: &str, text: &str| json!({ "id": id, "rev": 1, "type": "bullet", "text": text });
        let rich = |items: &[Value]| -> Page {
            let mut made = page(true, &[("z", "After", 1)]);
            let items = items
                .iter()
                .cloned()
                .map(|v| serde_json::from_value(v).unwrap());
            made.blocks.splice(0..0, items);
            made
        };
        let start = || rich(&[item("a", "one"), item("b", "two")]);
        let was = "- one\n- two";
        for (now, left) in [
            (
                "- one!\n- two\n- three\n- four",
                vec!["one!", "two", "three", "four", "After"],
            ),
            ("- two", vec!["two", "After"]),
        ] {
            let change = change(list(was), list(now), "a", None);
            let mut there = start();
            let first = plan(&mut there, [&change]);
            assert_eq!((texts(&there), first.clashed), (left, false));
            // Sent again after a lost answer.
            assert_eq!(plan(&mut there, [&change]), Plan::default());
        }
        let mut there = start();
        plan(&mut there, [&change(list(was), None, "a", None)]);
        assert_eq!(texts(&there), ["After"]);
        // An item changed there too: both are kept.
        let mut there = rich(&[item("a", "uno"), item("b", "two")]);
        let both = plan(
            &mut there,
            [&change(list(was), list("- one!\n- two"), "a", None)],
        );
        assert!(both.clashed);
        assert_eq!(texts(&there), ["uno", "- one!\n- two", "two", "After"]);
    }

    #[test]
    fn a_to_do_is_never_replaced_or_deleted() {
        let todo = json!({
            "id": "a", "rev": 1, "type": "todo", "text": "One", "level": 1,
            "notes": { "text": "Ring first" },
        });
        let todo: Block = serde_json::from_value(todo).unwrap();
        let new = Some(block(true, "a", "Changed", 1));
        for (was, now) in [
            (Some(todo.clone()), None),
            (Some(todo.clone()), new.clone()),
            (None, new),
        ] {
            let mut there = page(true, &[]);
            there.blocks.push(todo.clone());
            let plan = plan(&mut there, [&change(was, now, "a", None)]);
            assert_eq!(there.blocks[0], todo);
            let only_adds = |e: &Edit| matches!(e, Edit::InsertBlocks { .. });
            assert!(plan.edits.iter().all(only_adds) && plan.clashed);
        }
    }

    #[test]
    fn a_page_converted_since_still_takes_the_words() {
        for rich in [true, false] {
            let mut now = page(!rich, &START);
            let made = plan(&mut now, &changes(rich)[2..]);
            let sent = serde_json::to_value(&made.edits).unwrap();
            assert_eq!(sent[0]["text"], "Four");
            assert_eq!(texts(&now), ["One", "Two", "Three", "Four", "Five", "Last"]);
            assert_eq!(made.edits.len(), 2);
        }
    }
}

//! Rich table blocks (`spec/rich-format.md`): a grid of one-line cell
//! editors, edited in place. A cell's text and marks convert as a
//! paragraph's do (`doc`), so marks count code points the same way.

use rune::TextEdit;
use serde_json::{Value, json};

use crate::{api, doc};

pub struct Table {
    /// The block as the server last returned it (its `rev` goes up on save).
    pub block: api::Block,
    /// Rows of cells; the first row is the header.
    pub cells: Vec<Vec<TextEdit>>,
    /// Each column's alignment, as the block has it (`null` for none).
    align: Vec<Value>,
    /// When it last changed without being sent since.
    pub changed: Option<f64>,
    /// The cell last focused: its row and column.
    pub focus: Option<(usize, usize)>,
}

impl Table {
    pub fn of(block: &api::Block) -> Table {
        let rows = block.rest.get("rows").and_then(Value::as_array);
        let mut cells: Vec<Vec<TextEdit>> = rows
            .into_iter()
            .flatten()
            .map(|r| {
                r.as_array()
                    .into_iter()
                    .flatten()
                    .map(cell_editor)
                    .collect()
            })
            .collect();
        let width = cells.iter().map(Vec::len).max().unwrap_or(0).max(1);
        if cells.is_empty() {
            cells.push(Vec::new());
        }
        for row in &mut cells {
            row.resize_with(width, TextEdit::default);
        }
        let mut align: Vec<Value> = block
            .rest
            .get("align")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        align.resize(width, Value::Null);
        Table {
            block: block.clone(),
            cells,
            align,
            changed: None,
            focus: None,
        }
    }

    pub fn id(&self) -> &str {
        &self.block.id
    }

    pub fn width(&self) -> usize {
        self.cells.first().map_or(0, Vec::len)
    }

    /// A column's alignment: `left`, `center`, `right` or none.
    pub fn align(&self, col: usize) -> Option<&str> {
        self.align.get(col).and_then(Value::as_str)
    }

    /// The block's content as the server writes it (`doc::content`).
    pub fn content(&self) -> Value {
        let rows: Vec<Value> = self
            .cells
            .iter()
            .map(|r| r.iter().map(cell_value).collect())
            .collect();
        let mut v = json!({"type": "table", "rows": rows});
        if self.align.iter().any(|a| !a.is_null()) {
            v["align"] = Value::Array(self.align.clone());
        }
        v
    }

    /// Whether it holds what `block` has.
    pub fn same_as(&self, block: &api::Block) -> bool {
        doc::canon(&self.content()) == doc::canon(&doc::content(block))
    }

    /// Adds an empty row at `at` (0 is above the header, which then moves down).
    pub fn insert_row(&mut self, at: usize) {
        let width = self.width();
        let at = at.min(self.cells.len());
        self.cells
            .insert(at, (0..width).map(|_| TextEdit::default()).collect());
    }

    /// Adds an empty column at `at`.
    pub fn insert_col(&mut self, at: usize) {
        let at = at.min(self.width());
        for row in &mut self.cells {
            row.insert(at, TextEdit::default());
        }
        self.align.insert(at, Value::Null);
    }

    /// Removes a row; the last one stays.
    pub fn remove_row(&mut self, at: usize) {
        if self.cells.len() > 1 && at < self.cells.len() {
            self.cells.remove(at);
        }
    }

    /// Removes a column; the last one stays.
    pub fn remove_col(&mut self, at: usize) {
        if self.width() > 1 && at < self.width() {
            for row in &mut self.cells {
                row.remove(at);
            }
            self.align.remove(at);
        }
    }
}

/// A cell as a one-line editor with its marks.
fn cell_editor(cell: &Value) -> TextEdit {
    let mut para =
        json!({"type": "paragraph", "text": cell.get("text").cloned().unwrap_or_default()});
    if let Some(marks) = cell.get("marks") {
        para["marks"] = marks.clone();
    }
    doc::editor(&doc::doc_of(&[para]))
}

/// An editor's text and marks as a cell. A cell is one line.
fn cell_value(edit: &TextEdit) -> Value {
    let written = doc::written(edit);
    let para: Value = written
        .first()
        .and_then(|w| serde_json::from_str(w).ok())
        .unwrap_or_default();
    let text = para
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .replace('\n', " ");
    let mut cell = json!({ "text": text });
    if let Some(marks) = para.get("marks") {
        cell["marks"] = marks.clone();
    }
    cell
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(v: Value) -> api::Block {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn a_table_reads_and_writes_the_shared_fixtures_table_unchanged() {
        #[derive(serde::Deserialize)]
        struct Fixture {
            blocks: Vec<api::Block>,
        }
        let f: Fixture =
            serde_json::from_str(include_str!("../../spec/fixtures/rich/basic.json")).unwrap();
        let b = f.blocks.iter().find(|b| b.kind() == "table").unwrap();
        let t = Table::of(b);
        assert!(t.same_as(b), "{} vs {}", t.content(), doc::content(b));
        assert_eq!(t.align(1), Some("right"));
        // "a | b" stays one cell; the code mark stays on "`x|y`".
        assert_eq!(t.cells[1][1].text, "a | b");
        assert_eq!(t.content()["rows"][2][0]["marks"][0]["from"], 8);
    }

    #[test]
    fn rows_and_columns_add_and_remove_keeping_alignment_and_one_cell() {
        let b = block(
            json!({"id": "t1", "rev": 2, "type": "table", "align": [null, "right"],
            "rows": [[{"text": "A"}, {"text": "B"}], [{"text": "1"}, {"text": "2"}]]}),
        );
        let mut t = Table::of(&b);
        t.insert_col(1);
        t.cells[0][1].insert("Mid");
        t.insert_row(2);
        assert_eq!(
            t.content(),
            json!({"type": "table", "align": [null, null, "right"], "rows": [
                [{"text": "A"}, {"text": "Mid"}, {"text": "B"}],
                [{"text": "1"}, {"text": ""}, {"text": "2"}],
                [{"text": ""}, {"text": ""}, {"text": ""}],
            ]})
        );
        assert!(!t.same_as(&b));
        // Removing the right-aligned column drops `align`, all null now.
        t.remove_col(2);
        t.remove_row(2);
        t.remove_col(1);
        assert_eq!(
            t.content(),
            json!({"type": "table", "rows": [[{"text": "A"}], [{"text": "1"}]]})
        );
        t.remove_col(0);
        t.remove_row(1);
        t.remove_row(0);
        assert_eq!(
            t.content(),
            json!({"type": "table", "rows": [[{"text": "A"}]]})
        );
    }
}

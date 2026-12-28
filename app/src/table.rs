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
    /// Each column's share of the table's width; they sum to 1.
    widths: Vec<f32>,
    /// The widths as a column border's drag began, to restore on cancel.
    pub resizing: Option<Vec<f32>>,
    /// Its width on screen, in points, as last laid out.
    pub px: f32,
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
        let widths: Vec<f32> = block
            .rest
            .get("widths")
            .and_then(Value::as_array)
            .map(|w| {
                w.iter()
                    .filter_map(Value::as_f64)
                    .map(|w| w as f32)
                    .collect()
            })
            .filter(|w: &Vec<f32>| w.len() == width && w.iter().all(|w| *w > 0.0))
            .unwrap_or_else(|| vec![1.0 / width as f32; width]);
        Table {
            block: block.clone(),
            cells,
            align,
            widths,
            resizing: None,
            px: 0.0,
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

    /// Sets a column's alignment (`None` clears it).
    pub fn set_align(&mut self, col: usize, align: Option<&str>) {
        if let Some(a) = self.align.get_mut(col) {
            *a = align.map_or(Value::Null, |a| Value::String(a.into()));
        }
    }

    /// A column's share of the table's width.
    pub fn col_width(&self, col: usize) -> f32 {
        self.widths.get(col).copied().unwrap_or(0.0)
    }

    /// Moves the border after column `col` by `delta` of the table's width,
    /// from the widths a drag began with; neither column gets narrower than
    /// `min`.
    pub fn resize(&mut self, col: usize, delta: f32, min: f32) {
        let Some(start) = &self.resizing else {
            return;
        };
        let (Some(a), Some(b)) = (start.get(col), start.get(col + 1)) else {
            return;
        };
        let pair = a + b;
        let min = min.min(pair / 2.0);
        let left = (a + delta).clamp(min, pair - min);
        self.widths = start.clone();
        self.widths[col] = left;
        self.widths[col + 1] = pair - left;
    }

    /// Every column as wide as the others.
    pub fn equal_widths(&mut self) {
        let n = self.width().max(1);
        self.widths = vec![1.0 / n as f32; n];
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
        // Rounded as the server writes them (`spec/rich-format.md`).
        let widths: Vec<f64> = self
            .widths
            .iter()
            .map(|w| (*w as f64 * 1000.0).round() / 1000.0)
            .collect();
        if widths.iter().any(|w| *w != widths[0]) {
            v["widths"] = json!(widths);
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
        // The new column takes an equal share; the others shrink in step.
        let n = self.width() as f32;
        for w in &mut self.widths {
            *w *= (n - 1.0) / n;
        }
        self.widths.insert(at, 1.0 / n);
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
            let gone = self.widths.remove(at);
            for w in &mut self.widths {
                *w /= 1.0 - gone;
            }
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

    #[test]
    fn widths_resize_in_pairs_and_follow_column_changes() {
        let b = block(
            json!({"id": "t1", "rev": 1, "type": "table", "widths": [0.6, 0.4],
            "rows": [[{"text": "A"}, {"text": "B"}]]}),
        );
        let mut t = Table::of(&b);
        assert!(t.same_as(&b));
        // Dragging the border moves width between the two columns only,
        // from where the drag began, and stops at the narrower's minimum.
        t.resizing = Some(vec![0.6, 0.4]);
        t.resize(0, -0.1, 0.1);
        t.resize(0, -0.2, 0.1);
        assert_eq!(t.content()["widths"], json!([0.4, 0.6]));
        t.resize(0, 0.5, 0.1);
        assert_eq!(t.content()["widths"], json!([0.9, 0.1]));
        // A new column takes a third; the others keep their proportions.
        t.resizing = None;
        t.equal_widths();
        t.resizing = Some(vec![0.5, 0.5]);
        t.resize(0, 0.25, 0.1);
        t.insert_col(2);
        assert_eq!(t.content()["widths"], json!([0.5, 0.167, 0.333]));
        // Removing it gives its share back, and equal widths are left out.
        t.remove_col(2);
        assert_eq!(t.content()["widths"], json!([0.75, 0.25]));
        t.equal_widths();
        assert!(t.content().get("widths").is_none());
    }
}

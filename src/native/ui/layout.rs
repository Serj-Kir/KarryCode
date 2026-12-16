pub(in crate::native) const OVERVIEW_MIN_COLS: u16 = 100;
pub(in crate::native) const OVERVIEW_WIDTH: u16 = 28;
pub(in crate::native) const MAX_COMPOSER_LINES: usize = 4;

/// Half-open rectangle in terminal cells: `[x .. x + w)` × `[y .. y + h)`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::native) struct Rect {
    pub x: u16,
    pub y: u16,
    pub w: u16,
    pub h: u16,
}

impl Rect {
    pub(in crate::native) const fn new(x: u16, y: u16, w: u16, h: u16) -> Self {
        Self { x, y, w, h }
    }

    #[allow(dead_code)]
    pub(in crate::native) const fn xywh(self) -> (u16, u16, u16, u16) {
        (self.x, self.y, self.w, self.h)
    }

    pub(in crate::native) const fn right(self) -> u16 {
        self.x.saturating_add(self.w)
    }

    pub(in crate::native) const fn bottom(self) -> u16 {
        self.y.saturating_add(self.h)
    }

    pub(in crate::native) const fn contains(self, col: u16, row: u16) -> bool {
        col >= self.x && col < self.right() && row >= self.y && row < self.bottom()
    }

    #[allow(dead_code)]
    pub(in crate::native) const fn is_empty(self) -> bool {
        self.w == 0 || self.h == 0
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(in crate::native) struct Layout {
    pub cols: u16,
    pub rows: u16,
    pub tabs: Rect,
    pub history: Rect,
    pub editor: Rect,
    pub text: Rect,
    pub divider_row: u16,
    pub settings: Rect,
    pub caret_row: u16,
    pub picker: Option<Rect>,
    pub hints: Rect,
    pub rail: Option<Rect>,
}

/// Computes all screen regions from one shared cell geometry.
/// Leaves the last column free (`cols - 1`) to avoid auto-wrap artifacts across terminals.
pub(in crate::native) fn compute(
    cols: u16,
    rows: u16,
    overview: bool,
    lines: usize,
    choices: u16,
) -> Layout {
    let usable_w = cols.saturating_sub(1).max(1);
    let hints_h = u16::from(rows >= 6);
    let body_h = rows.saturating_sub(hints_h);

    // Overview rail runs full height (rows) seamlessly under y=0 tab bar, matching overview.png.
    let rail =
        (overview && cols >= OVERVIEW_MIN_COLS && usable_w > OVERVIEW_WIDTH + 20).then(|| {
            let rail_x = usable_w - OVERVIEW_WIDTH;
            Rect::new(rail_x, 0, OVERVIEW_WIDTH, rows)
        });

    let left_w = rail.map_or(usable_w, |r| r.x);
    let hints = if hints_h > 0 {
        Rect::new(0, rows - 1, left_w, 1)
    } else {
        Rect::default()
    };
    let tabs_h = u16::from(body_h >= 6);
    let tabs = if tabs_h > 0 {
        Rect::new(0, 0, left_w, 1)
    } else {
        Rect::default()
    };

    let hist_top = if tabs_h > 0 && rows >= 20 {
        tabs_h + 1
    } else {
        tabs_h
    };
    let avail_h = body_h.saturating_sub(hist_top);
    let picker_h = if choices == 0 {
        0
    } else {
        choices.min(avail_h.saturating_sub(6))
    };

    let wanted_lines = lines.clamp(1, MAX_COMPOSER_LINES) as u16;
    // Normal height uses 3 rows for 1..=3 text lines (centering single-line text on row 24 in 120x30)
    // and grows up to 4 text rows. On short screens (e.g. 40x14), reduce reserve before hiding history.
    let space_without_picker = avail_h.saturating_sub(picker_h);
    let min_history = if space_without_picker >= 10 { 3 } else { 1 };
    let max_editor_h = space_without_picker.saturating_sub(min_history).max(5);
    let desired_text_rows = if space_without_picker >= 12 {
        wanted_lines.max(3)
    } else {
        wanted_lines.min(2)
    };
    let text_rows = desired_text_rows
        .min(max_editor_h.saturating_sub(4).max(1))
        .max(1);
    // Editor frame: 1 top border + text_rows + 1 divider + 1 settings row + 1 bottom border
    let editor_h = (text_rows + 4).min(space_without_picker.max(1));
    let editor_y = body_h.saturating_sub(picker_h.saturating_add(editor_h));

    let editor_x = u16::from(left_w >= 4);
    let editor_w = left_w.saturating_sub(editor_x);
    let editor = Rect::new(editor_x, editor_y, editor_w, editor_h);

    let inner_x = editor.x.saturating_add(1);
    let inner_w = editor.w.saturating_sub(2);
    let text = Rect::new(inner_x, editor.y.saturating_add(1), inner_w, text_rows);
    let divider_row = text.bottom();
    let settings = Rect::new(inner_x, divider_row.saturating_add(1), inner_w, 1);

    // Single-line input centers vertically inside the 3-row text box (row 24 on 120x30).
    let caret_row = if lines <= 1 && text_rows >= 3 {
        text.y.saturating_add(1)
    } else {
        text.y
    };

    let picker = (picker_h > 0).then(|| Rect::new(inner_x, editor.bottom(), inner_w, picker_h));

    let hist_x: u16 = if left_w >= 6 { 2 } else { 0 };
    let hist_w = left_w.saturating_sub(hist_x + u16::from(left_w >= 6));
    let hist_h = editor.y.saturating_sub(hist_top);
    let history = Rect::new(hist_x, hist_top, hist_w, hist_h);

    Layout {
        cols,
        rows,
        tabs,
        history,
        editor,
        text,
        divider_row,
        settings,
        caret_row,
        picker,
        hints,
        rail,
    }
}

/// Computes layout when an inline bottom panel (e.g., grouped Questions / Summary)
/// replaces the composer box while keeping top tabs, history, hints, and wide rail aligned.
pub(in crate::native) fn compute_panel_box(
    cols: u16,
    rows: u16,
    overview: bool,
    wanted_h: u16,
) -> Layout {
    let base = compute(cols, rows, overview, 1, 0);
    let body_h = rows.saturating_sub(base.hints.h);
    let hist_top = base.history.y;
    let avail_h = body_h.saturating_sub(hist_top);
    let min_history = if avail_h >= 14 { 3 } else { 1 };
    let max_panel_h = avail_h.saturating_sub(min_history).max(5);
    let panel_h = wanted_h.clamp(5, max_panel_h).min(avail_h.max(1));
    let panel_y = body_h.saturating_sub(panel_h);
    let left_w = base.tabs.w;
    let panel_x: u16 = if left_w >= 8 { 2 } else { base.editor.x };
    let panel_w = left_w
        .saturating_sub(if left_w >= 8 { 3 } else { base.editor.x })
        .max(12.min(left_w));
    let editor = Rect::new(panel_x, panel_y, panel_w, panel_h);
    let inner = Rect::new(
        editor.x.saturating_add(1),
        editor.y.saturating_add(1),
        editor.w.saturating_sub(2),
        editor.h.saturating_sub(2),
    );
    let hist_h = editor.y.saturating_sub(hist_top);
    let history = Rect::new(base.history.x, hist_top, base.history.w, hist_h);
    Layout {
        history,
        editor,
        text: inner,
        divider_row: editor.bottom().saturating_sub(1),
        settings: Rect::default(),
        caret_row: inner.y,
        picker: None,
        ..base
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui12_07_geometry_invariants() {
        for (cols, rows, overview, lines, choices) in [
            (120, 30, true, 1, 0),
            (120, 30, false, 1, 0),
            (120, 30, true, 4, 4),
            (99, 24, true, 1, 0),
            (100, 24, true, 1, 0),
            (80, 24, true, 2, 3),
            (40, 14, true, 1, 2),
        ] {
            let l = compute(cols, rows, overview, lines, choices);
            // Last column always free
            assert!(l.editor.right() < cols, "{cols}x{rows}");
            assert!(l.history.right() < cols, "{cols}x{rows}");
            if let Some(rail) = l.rail {
                assert!(rail.right() < cols, "{cols}x{rows}");
                assert!(l.editor.right() <= rail.x, "editor overlaps rail");
            }
            // Non-overlapping vertical bands
            assert!(l.tabs.bottom() <= l.history.y);
            assert!(l.history.bottom() <= l.editor.y);
            if let Some(picker) = l.picker {
                assert_eq!(picker.y, l.editor.bottom());
                assert!(picker.bottom() <= l.hints.y);
            } else {
                assert!(l.editor.bottom() <= l.hints.y);
            }
            assert!(l.text.contains(l.text.x, l.caret_row));
        }
    }

    #[test]
    fn tui12_08_frame() {
        let l = compute(120, 30, true, 1, 0);
        assert_eq!(l.editor.xywh(), (1, 22, 90, 7));
        assert_eq!(l.rail.unwrap().xywh(), (91, 0, 28, 30));
        assert_eq!(l.history.y, 2);
        assert_eq!(l.caret_row, 24);
        assert_eq!(compute(120, 30, false, 1, 0).editor.xywh(), (1, 22, 118, 7));
        assert!(compute(99, 24, true, 1, 0).rail.is_none());
        assert!(compute(100, 24, true, 1, 0).rail.is_some());
    }

    #[test]
    fn tui12_14_questions_panel_fits_40x14_and_120x30() {
        for (cols, rows, overview) in [(40, 14, true), (80, 24, false), (120, 30, true)] {
            let l = compute_panel_box(cols, rows, overview, 12);
            assert!(l.editor.right() < cols);
            assert!(l.editor.bottom() <= l.hints.y);
            assert!(l.tabs.bottom() <= l.history.y);
            assert!(l.history.bottom() <= l.editor.y);
            assert!(l.editor.h >= 5);
            if let Some(rail) = l.rail {
                assert!(l.editor.right() <= rail.x);
            }
        }
    }
}

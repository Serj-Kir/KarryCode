use crate::native::catalog::{self, Entry, Scope};

/// Computes the height of the command picker below the composer.
/// - `rows > 30`: expands smoothly with console height (up to 16 items)
/// - `20..=30`: at most 4 items
/// - `17..=19`: at most 3 items
/// - `14..=16`: at most 2 items
///
/// When `matches == 0`, reserves 1 inactive row ("No matches").
pub(in crate::native) fn height(rows: u16, matches: usize) -> u16 {
    let cap = if rows > 30 {
        (4 + (rows - 30).div_ceil(2)).min(16)
    } else if rows >= 20 {
        4
    } else if rows >= 17 {
        3
    } else {
        2
    };
    (matches.max(1) as u16).min(cap)
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(in crate::native) struct Picker {
    pub open: bool,
    pub query: String,
    pub selected: usize,
    pub first: usize,
    pub from_slash: bool,
    total: usize,
    visible: usize,
}

impl Picker {
    pub(in crate::native) fn open_over_draft(&mut self) {
        self.open = true;
        self.query.clear();
        self.selected = 0;
        self.first = 0;
        self.from_slash = false;
    }

    pub(in crate::native) fn open_from_slash(&mut self) {
        self.open = true;
        self.query.clear();
        self.selected = 0;
        self.first = 0;
        self.from_slash = true;
    }

    pub(in crate::native) fn close(&mut self) {
        self.open = false;
        self.query.clear();
        self.selected = 0;
        self.first = 0;
        self.from_slash = false;
        self.total = 0;
        self.visible = 0;
    }

    pub(in crate::native) fn matches(&self, scope: Scope) -> Vec<Entry> {
        catalog::find(&self.query, scope)
    }

    /// Synchronizes total match count and visible height, clamping selection and scroll offset.
    pub(in crate::native) fn sync(&mut self, rows: u16, total: usize) -> u16 {
        let shown = height(rows, total);
        self.total = total;
        self.visible = usize::from(shown);
        if total == 0 {
            self.selected = 0;
            self.first = 0;
        } else {
            self.selected = self.selected.min(total - 1);
            let max_first = total.saturating_sub(self.visible);
            self.first = self.first.min(self.selected).min(max_first);
            if self.selected >= self.first + self.visible {
                self.first = self.selected + 1 - self.visible;
            }
        }
        shown
    }

    /// Advances selection by `delta` (clamping to `[0, total - 1]`) and scrolls the visible window.
    pub(in crate::native) fn advance(&mut self, delta: i32) {
        if self.total == 0 {
            self.selected = 0;
            self.first = 0;
            return;
        }
        let next =
            (self.selected as isize + delta as isize).clamp(0, (self.total - 1) as isize) as usize;
        self.select_index(next);
    }

    /// Moves selection by one step with wrap-around at list boundaries (for Up/Down arrows).
    pub(in crate::native) fn step_wrap(&mut self, delta: i32) {
        if self.total == 0 {
            self.selected = 0;
            self.first = 0;
            return;
        }
        let len = self.total as isize;
        let next = (self.selected as isize + delta as isize).rem_euclid(len) as usize;
        self.select_index(next);
    }

    pub(in crate::native) fn home(&mut self) {
        self.select_index(0);
    }

    pub(in crate::native) fn end(&mut self) {
        if self.total > 0 {
            self.select_index(self.total - 1);
        }
    }

    pub(in crate::native) fn page_size(&self) -> i32 {
        (self.visible.max(1)) as i32
    }

    fn select_index(&mut self, next: usize) {
        if self.total == 0 {
            self.selected = 0;
            self.first = 0;
            return;
        }
        self.selected = next.min(self.total - 1);
        let vis = self.visible.max(1);
        if self.selected < self.first {
            self.first = self.selected;
        } else if self.selected >= self.first + vis {
            self.first = self.selected + 1 - vis;
        }
        self.first = self.first.min(self.total.saturating_sub(vis));
    }

    pub(in crate::native) fn push_char(&mut self, ch: char) {
        if self.query.chars().count() < 40 && !ch.is_control() {
            self.query.push(ch);
            self.selected = 0;
            self.first = 0;
        }
    }

    /// Pops one character from the search query. Returns `false` if query was already empty.
    pub(in crate::native) fn backspace(&mut self) -> bool {
        if self.query.pop().is_some() {
            self.selected = 0;
            self.first = 0;
            true
        } else {
            false
        }
    }

    pub(in crate::native) fn clear_query(&mut self) -> bool {
        if self.query.is_empty() {
            false
        } else {
            self.query.clear();
            self.selected = 0;
            self.first = 0;
            true
        }
    }

    /// Returns the thumb row index within `0..visible` when the list scrolls.
    pub(in crate::native) fn scrollbar_thumb(&self) -> Option<usize> {
        if self.total <= self.visible || self.visible == 0 {
            return None;
        }
        if self.visible == 1 {
            return Some(0);
        }
        let range = self.total - self.visible;
        let thumb = ((self.visible - 1) * self.first + range / 2) / range;
        Some(thumb.min(self.visible - 1))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui12_09_height() {
        assert_eq!(
            [14, 16, 17, 19, 20, 30].map(|h| height(h, 35)),
            [2, 2, 3, 3, 4, 4]
        );
        assert_eq!([0, 1, 2, 9].map(|n| height(30, n)), [1, 1, 2, 4]);
        // Tall consoles expand the command list smoothly up to 16 visible commands
        assert_eq!(
            [32, 36, 40, 46, 54, 80].map(|h| height(h, 35)),
            [5, 7, 9, 12, 16, 16]
        );
    }

    #[test]
    fn tui12_09_scroll_narrow_and_empty_search() {
        let mut p = Picker::default();
        p.open_over_draft();
        let all = p.matches(Scope::normal());
        assert!(all.len() > 4);
        assert_eq!(p.sync(30, all.len()), 4);

        // Jump to End, check scrollbar at bottom
        p.end();
        assert_eq!(p.selected, all.len() - 1);
        assert_eq!(p.first, all.len() - 4);
        assert_eq!(p.scrollbar_thumb(), Some(3));

        // Narrow query after End -> selected and first clamp cleanly
        p.push_char('s');
        p.push_char('t');
        let narrowed = p.matches(Scope::normal());
        assert!(!narrowed.is_empty());
        let h = p.sync(30, narrowed.len());
        assert_eq!(h, height(30, narrowed.len()));
        assert!(p.selected < narrowed.len());
        assert_eq!(p.first, 0);

        // Empty result keeps 1 inactive row without panicking on advance/end
        p.query = "zzznomatch999".into();
        let empty = p.matches(Scope::normal());
        assert!(empty.is_empty());
        assert_eq!(p.sync(30, empty.len()), 1);
        p.advance(1);
        p.advance(-1);
        p.end();
        assert_eq!(p.selected, 0);
        assert_eq!(p.first, 0);
        assert_eq!(p.scrollbar_thumb(), None);

        // Bilingual search matches Russian & English descriptions
        p.query = "тема".into();
        assert!(p.matches(Scope::normal()).iter().any(|e| e.key == "/theme"));
        p.query = "permissions".into();
        assert!(
            p.matches(Scope::normal())
                .iter()
                .any(|e| e.key == "/permissions")
        );
    }
}

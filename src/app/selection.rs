use std::collections::HashSet;

/// Estado de selección múltiple con soporte O(1) para `select_all` (sin poblar
/// cientos de miles de índices en un `HashSet` cuando el usuario pulsa Ctrl+A).
#[derive(Default)]
pub(super) struct SelectionState {
    /// Si es `true`, todos los índices `[0..total)` están seleccionados EXCEPTO `items`.
    /// Si es `false`, únicamente los índices en `items` están seleccionados.
    all_selected: bool,
    items: HashSet<usize>,
    anchor: Option<usize>,
}

impl SelectionState {
    pub(super) fn new() -> Self {
        Self::default()
    }

    pub(super) fn clear(&mut self) {
        self.all_selected = false;
        self.items.clear();
        self.anchor = None;
    }

    #[inline]
    pub(super) fn count(&self, total: usize) -> usize {
        if self.all_selected {
            total.saturating_sub(self.items.len())
        } else {
            self.items.len()
        }
    }

    #[inline]
    pub(super) fn is_empty(&self, total: usize) -> bool {
        self.count(total) == 0
    }

    #[inline]
    pub(super) fn contains(&self, idx: usize, total: usize) -> bool {
        if idx >= total {
            return false;
        }
        if self.all_selected {
            !self.items.contains(&idx)
        } else {
            self.items.contains(&idx)
        }
    }

    pub(super) fn toggle(&mut self, idx: usize, total: usize) -> bool {
        if idx >= total {
            return false;
        }
        if self.all_selected {
            if !self.items.remove(&idx) {
                self.items.insert(idx);
            }
            if self.items.len() >= total {
                self.clear();
                return true;
            }
        } else if !self.items.remove(&idx) {
            self.items.insert(idx);
        }
        self.anchor = Some(idx);
        true
    }

    pub(super) fn select_range(&mut self, to_idx: usize, total: usize) -> bool {
        if to_idx >= total || total == 0 {
            return false;
        }
        let from = self.anchor.unwrap_or(to_idx).min(total - 1);
        let (lo, hi) = if from <= to_idx {
            (from, to_idx)
        } else {
            (to_idx, from)
        };
        if self.all_selected {
            for i in lo..=hi {
                self.items.remove(&i);
            }
        } else {
            for i in lo..=hi {
                self.items.insert(i);
            }
        }
        if self.anchor.is_none() {
            self.anchor = Some(to_idx);
        }
        true
    }

    pub(super) fn select_all(&mut self, total: usize) {
        if total == 0 {
            self.clear();
            return;
        }
        self.all_selected = true;
        self.items.clear();
        if self.anchor.is_none() {
            self.anchor = Some(0);
        }
    }

    pub(super) fn is_all_selected(&self) -> bool {
        self.all_selected
    }

    pub(super) fn raw_items(&self) -> &HashSet<usize> {
        &self.items
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_toggle_range_and_o1_select_all() {
        let mut sel = SelectionState::new();
        assert!(sel.is_empty(10));

        assert!(sel.toggle(2, 10));
        assert!(sel.contains(2, 10));
        assert_eq!(sel.count(10), 1);

        // Shift-select range 2..=5
        assert!(sel.select_range(5, 10));
        assert_eq!(sel.count(10), 4);
        assert!(sel.contains(4, 10));

        // O(1) select_all on 100_000 items
        sel.select_all(100_000);
        assert_eq!(sel.count(100_000), 100_000);
        assert!(sel.contains(99_999, 100_000));
        assert!(sel.raw_items().is_empty());

        // Deselect one item while in all_selected mode
        assert!(sel.toggle(50, 100_000));
        assert_eq!(sel.count(100_000), 99_999);
        assert!(!sel.contains(50, 100_000));
        assert!(sel.contains(51, 100_000));

        // Range re-selects item 50
        assert!(sel.select_range(50, 100_000));
        assert!(sel.contains(50, 100_000));
        assert_eq!(sel.count(100_000), 100_000);
    }
}

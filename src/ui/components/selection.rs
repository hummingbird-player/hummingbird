use std::{hash::Hash, rc::Rc, sync::atomic::Ordering};

use gpui::{App, AppContext, ClickEvent, Context, Entity, Global, InteractiveElement, actions};
use rustc_hash::{FxHashMap, FxHashSet};

use crate::{
    settings::SettingsGlobal,
    ui::components::{modal::ModalActive, popover::PopoverActive},
};

actions!(selection, [ClearSelection]);

/// Returns `None` once the list is gone, otherwise whether anything was selected.
type SelectionClearer = Box<dyn Fn(&mut App) -> Option<bool>>;

/// Every live selection in the app, so Escape can clear them all.
#[derive(Default)]
pub struct SelectionRegistry {
    clearers: Vec<SelectionClearer>,
}

impl Global for SelectionRegistry {}

/// Registers a list whose selection should be cleared by [`clear_all_selections`].
pub fn register_selection_clearer(
    cx: &mut App,
    clear: impl Fn(&mut App) -> Option<bool> + 'static,
) {
    cx.default_global::<SelectionRegistry>()
        .clearers
        .push(Box::new(clear));
}

/// Clears the selection of every list. Returns whether anything was selected.
pub fn clear_all_selections(cx: &mut App) -> bool {
    let clearers = std::mem::take(&mut cx.default_global::<SelectionRegistry>().clearers);
    let mut cleared = false;
    let mut alive = Vec::with_capacity(clearers.len());
    for clear in clearers {
        if let Some(had_selection) = clear(cx) {
            cleared |= had_selection;
            alive.push(clear);
        }
    }
    // keep anything registered while the clearers ran
    let registry = cx.default_global::<SelectionRegistry>();
    alive.append(&mut registry.clearers);
    registry.clearers = alive;
    cleared
}

/// Whether a dialog or popover is showing, in which case Escape belongs to it.
pub fn overlay_open(cx: &App) -> bool {
    cx.try_global::<ModalActive>()
        .is_some_and(|active| active.0.load(Ordering::Relaxed))
        || cx
            .try_global::<PopoverActive>()
            .is_some_and(|active| active.0.load(Ordering::Relaxed))
}

pub fn handle_clear_selection(cx: &mut App) {
    if overlay_open(cx) || !clear_all_selections(cx) {
        cx.propagate();
    }
}

/// The set of selected row indices in a list, plus the anchor used for shift+click ranges.
#[derive(Default)]
pub struct ListSelection {
    selected: FxHashSet<usize>,
    anchor: Option<usize>,
}

impl ListSelection {
    pub fn new(cx: &mut App) -> Entity<Self> {
        let selection = cx.new(|_| Self::default());
        let weak = selection.downgrade();
        register_selection_clearer(cx, move |cx| {
            let selection = weak.upgrade()?;
            let had_selection = !selection.read(cx).is_empty();
            selection.update(cx, |selection, cx| selection.clear(cx));
            Some(had_selection)
        });
        selection
    }

    pub fn is_empty(&self) -> bool {
        self.selected.is_empty()
    }

    pub fn contains(&self, index: usize) -> bool {
        self.selected.contains(&index)
    }

    pub fn is_multi(&self) -> bool {
        self.selected.len() > 1
    }

    /// Whether `index` is part of a selection of more than one row.
    pub fn is_multi_with(&self, index: usize) -> bool {
        self.is_multi() && self.contains(index)
    }

    /// The selected indices in ascending (display) order.
    pub fn indices(&self) -> Vec<usize> {
        let mut indices: Vec<usize> = self.selected.iter().copied().collect();
        indices.sort_unstable();
        indices
    }

    pub fn clear(&mut self, cx: &mut Context<Self>) {
        if self.selected.is_empty() && self.anchor.is_none() {
            return;
        }
        self.selected.clear();
        self.anchor = None;
        cx.notify();
    }

    /// Selects only `index`.
    pub fn select(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.selected.len() == 1 && self.selected.contains(&index) {
            self.anchor = Some(index);
            return;
        }
        self.selected.clear();
        self.selected.insert(index);
        self.anchor = Some(index);
        cx.notify();
    }

    /// Adds `index` to the selection, or removes it if it is already selected.
    pub fn toggle(&mut self, index: usize, cx: &mut Context<Self>) {
        if self.selected.remove(&index) {
            if self.anchor == Some(index) {
                self.anchor = self.selected.iter().copied().min();
            }
        } else {
            self.selected.insert(index);
            self.anchor = Some(index);
        }
        cx.notify();
    }

    /// Selects every row between the anchor (or `fallback_anchor`) and `index`.
    pub fn select_range(
        &mut self,
        index: usize,
        fallback_anchor: Option<usize>,
        cx: &mut Context<Self>,
    ) {
        let anchor = self.anchor.or(fallback_anchor).unwrap_or(index);
        self.anchor = Some(anchor);
        self.selected.clear();
        self.selected.extend(anchor.min(index)..=anchor.max(index));
        cx.notify();
    }

    /// Keeps the same rows selected after the list's rows were replaced.
    pub fn remap<I: Eq + Hash>(&mut self, previous: &[I], next: &[I], cx: &mut Context<Self>) {
        if self.selected.is_empty() {
            return;
        }

        let positions: FxHashMap<&I, usize> = next
            .iter()
            .enumerate()
            .map(|(index, id)| (id, index))
            .collect();
        let moved = |index: usize| {
            previous
                .get(index)
                .and_then(|id| positions.get(id))
                .copied()
        };

        self.selected = self.selected.iter().filter_map(|&i| moved(i)).collect();
        self.anchor = self.anchor.and_then(moved);
        cx.notify();
    }
}

/// What a click on a row should do once the selection has been updated.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickOutcome {
    /// Open, play, or navigate to the row.
    Open,
    /// The click only changed the selection.
    Selected,
    /// The click should be ignored (e.g. the second half of a double click).
    Ignored,
}

/// Applies the standard selection behaviour for a click on the row at `index`.
pub fn handle_click(
    selection: &Entity<ListSelection>,
    index: usize,
    event: &ClickEvent,
    select_on_click: bool,
    fallback_anchor: Option<usize>,
    cx: &mut App,
) -> ClickOutcome {
    let modifiers = event.modifiers();

    if modifiers.control || modifiers.platform {
        selection.update(cx, |s, cx| s.toggle(index, cx));
        return ClickOutcome::Selected;
    }

    if modifiers.shift {
        selection.update(cx, |s, cx| s.select_range(index, fallback_anchor, cx));
        return ClickOutcome::Selected;
    }

    if select_on_click {
        if event.click_count() >= 2 {
            ClickOutcome::Open
        } else {
            selection.update(cx, |s, cx| s.select(index, cx));
            ClickOutcome::Selected
        }
    } else if event.click_count() >= 2 {
        // the first click of the pair already opened the row
        ClickOutcome::Ignored
    } else {
        selection.update(cx, |s, cx| s.clear(cx));
        ClickOutcome::Open
    }
}

/// Selects a right-clicked row unless it's already part of the selection.
pub fn select_for_context_menu(selection: &Entity<ListSelection>, index: usize, cx: &mut App) {
    if !selection.read(cx).contains(index) {
        selection.update(cx, |s, cx| s.select(index, cx));
    }
}

/// Clears a list's selection when the mouse is pressed outside the list.
pub trait ClearSelectionOnClickOutside: InteractiveElement + Sized {
    /// Skipped while an overlay is open, so menu items can still act on the selection.
    fn clear_selection_on_click_outside(self, selection: &Entity<ListSelection>) -> Self {
        let selection = selection.downgrade();
        self.on_mouse_down_out(move |_, _, cx| {
            if overlay_open(cx) {
                return;
            }
            if let Some(selection) = selection.upgrade() {
                selection.update(cx, |selection, cx| selection.clear(cx));
            }
        })
    }
}

impl<E: InteractiveElement> ClearSelectionOnClickOutside for E {}

/// Whether a plain click on a library row selects it (and a double click opens it).
pub fn library_select_on_click(cx: &App) -> bool {
    cx.global::<SettingsGlobal>()
        .model
        .read(cx)
        .interface
        .library_select_on_click
}

/// Resolves the identifiers of the selected rows, in display order.
pub type SelectedIds<I> = Rc<dyn Fn(&App) -> Vec<I>>;

/// A row's view of the list selection it belongs to.
pub struct RowSelection<I> {
    pub selection: Entity<ListSelection>,
    /// Returns the identifiers of every selected row, in display order.
    pub selected_ids: SelectedIds<I>,
}

impl<I> Clone for RowSelection<I> {
    fn clone(&self) -> Self {
        Self {
            selection: self.selection.clone(),
            selected_ids: self.selected_ids.clone(),
        }
    }
}

impl<I> RowSelection<I> {
    pub fn new(selection: Entity<ListSelection>, selected_ids: SelectedIds<I>) -> Self {
        Self {
            selection,
            selected_ids,
        }
    }

    /// The identifiers of the selection if `index` is part of a multi-row selection.
    pub fn multi_ids(&self, index: usize, cx: &App) -> Option<Vec<I>> {
        self.selection
            .read(cx)
            .is_multi_with(index)
            .then(|| (self.selected_ids)(cx))
    }
}

/// Builds a [`SelectedIds`] resolver over a fixed list of identifiers.
pub fn ids_from_list<I: Clone + 'static>(
    selection: &Entity<ListSelection>,
    items: std::sync::Arc<Vec<I>>,
) -> SelectedIds<I> {
    let selection = selection.downgrade();
    Rc::new(move |cx: &App| {
        let Some(selection) = selection.upgrade() else {
            return Vec::new();
        };
        selection
            .read(cx)
            .indices()
            .into_iter()
            .filter_map(|index| items.get(index).cloned())
            .collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn ranges_and_toggles(cx: &mut gpui::TestAppContext) {
        let selection = cx.update(ListSelection::new);
        cx.update(|cx| {
            selection.update(cx, |s, cx| {
                s.select(2, cx);
                s.select_range(5, None, cx);
            });
            assert_eq!(selection.read(cx).indices(), vec![2, 3, 4, 5]);

            selection.update(cx, |s, cx| s.toggle(3, cx));
            assert_eq!(selection.read(cx).indices(), vec![2, 4, 5]);
            assert!(selection.read(cx).is_multi_with(4));
            assert!(!selection.read(cx).is_multi_with(3));

            // the range keeps its original anchor (2)
            selection.update(cx, |s, cx| s.select_range(0, None, cx));
            assert_eq!(selection.read(cx).indices(), vec![0, 1, 2]);

            // ctrl+click moves the anchor to the added row
            selection.update(cx, |s, cx| {
                s.toggle(5, cx);
                s.select_range(4, None, cx);
            });
            assert_eq!(selection.read(cx).indices(), vec![4, 5]);
        });
    }

    #[gpui::test]
    fn range_uses_fallback_anchor(cx: &mut gpui::TestAppContext) {
        let selection = cx.update(ListSelection::new);
        cx.update(|cx| {
            selection.update(cx, |s, cx| s.select_range(1, Some(4), cx));
            assert_eq!(selection.read(cx).indices(), vec![1, 2, 3, 4]);
        });
    }

    #[gpui::test]
    fn clear_all_clears_live_selections(cx: &mut gpui::TestAppContext) {
        let first = cx.update(ListSelection::new);
        let second = cx.update(ListSelection::new);
        cx.update(|cx| {
            assert!(!clear_all_selections(cx));

            second.update(cx, |s, cx| s.select(3, cx));
            assert!(clear_all_selections(cx));
            assert!(first.read(cx).is_empty());
            assert!(second.read(cx).is_empty());
            assert!(!clear_all_selections(cx));
        });

        drop(first);
        cx.run_until_parked();
        cx.update(|cx| {
            second.update(cx, |s, cx| s.select(1, cx));
            assert!(clear_all_selections(cx));
            assert_eq!(cx.global::<SelectionRegistry>().clearers.len(), 1);
        });
    }

    #[gpui::test]
    fn remap_follows_rows(cx: &mut gpui::TestAppContext) {
        let selection = cx.update(ListSelection::new);
        cx.update(|cx| {
            selection.update(cx, |s, cx| {
                s.select(0, cx);
                s.toggle(2, cx);
                s.remap(&[10, 11, 12], &[12, 13, 10], cx);
            });
            assert_eq!(selection.read(cx).indices(), vec![0, 2]);

            selection.update(cx, |s, cx| s.remap(&[12, 13, 10], &[13], cx));
            assert!(selection.read(cx).is_empty());
        });
    }
}

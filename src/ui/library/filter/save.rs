use cntp_i18n::tr;
use gpui::*;

use crate::ui::{
    components::{
        button::{ButtonIntent, button},
        modal::modal,
        textbox::Textbox,
    },
    library::collections::{CollectionKind, collection, create_collection, save_collection_filter},
};

use super::FilterState;

/// Whether `state` belongs to a collection and differs from its saved filter.
pub fn has_unsaved_changes(state: &Entity<FilterState>, cx: &App) -> bool {
    let state = state.read(cx);
    state
        .collection
        .and_then(|id| collection(cx, id))
        .is_some_and(|collection| collection.filter != state.snapshot())
}

/// Saves `state` over the filter of the collection it belongs to.
pub fn save_changes(state: &Entity<FilterState>, cx: &mut App) {
    let state = state.read(cx);
    if let Some(id) = state.collection {
        let filter = state.snapshot();
        save_collection_filter(cx, id, filter);
    }
}

/// Resets `state` to the saved filter of the collection it belongs to.
pub fn discard_changes(state: &Entity<FilterState>, cx: &mut App) {
    let Some(saved) = state
        .read(cx)
        .collection
        .and_then(|id| collection(cx, id))
        .map(|collection| collection.filter)
    else {
        return;
    };
    state.update(cx, |state, cx| {
        state.restore(&saved);
        cx.notify();
    });
}

/// Resets `state` to how its view starts: closed, with no filters, or with its saved filters
/// when it belongs to a collection.
pub fn reset_to_default(state: &Entity<FilterState>, cx: &mut App) {
    state.update(cx, |state, cx| {
        state.clear();
        state.open = false;
        cx.notify();
    });
    discard_changes(state, cx);
}

/// Whether `state` can be saved as a new collection.
pub fn can_save_as_collection(state: &FilterState) -> bool {
    state.active_count() > 0 && CollectionKind::from_table_key(state.table_key).is_some()
}

/// The dialog that names a new collection made from the current filters.
pub struct SaveCollectionDialog {
    state: Entity<FilterState>,
    open: bool,
    name_input: Entity<Textbox>,
}

impl SaveCollectionDialog {
    pub fn new(cx: &mut App, state: Entity<FilterState>) -> Entity<Self> {
        cx.new(|cx| {
            let weak_self = cx.entity().downgrade();
            let name_input = Textbox::new_with_submit(cx, StyleRefinement::default(), move |cx| {
                if let Some(entity) = weak_self.upgrade() {
                    entity.update(cx, |this: &mut Self, cx| this.submit(cx));
                }
            });

            Self {
                state,
                open: false,
                name_input,
            }
        })
    }

    pub fn show(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.open = true;
        self.name_input.update(cx, |input, cx| input.reset(cx));
        self.name_input.read(cx).focus_handle().focus(window, cx);
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.open = false;
        cx.notify();
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let name = self.name_input.read(cx).value(cx).trim().to_string();
        if name.is_empty() {
            return;
        }
        let state = self.state.read(cx);
        let Some(kind) = CollectionKind::from_table_key(state.table_key) else {
            return;
        };
        let filter = state.snapshot();
        // the filters now live in the new collection, so the view they came from goes back
        // to its default state
        let source = self.state.clone();
        create_collection(cx, name, kind, filter, move |cx| {
            reset_to_default(&source, cx)
        });
        self.close(cx);
    }
}

impl Render for SaveCollectionDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.open {
            return div().into_any_element();
        }

        let weak = cx.entity().downgrade();

        modal()
            .on_exit(move |_, cx| {
                weak.update(cx, |this, cx| this.close(cx)).ok();
            })
            .child(
                div()
                    .w(px(300.0))
                    .max_w_full()
                    .p(px(8.0))
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(self.name_input.clone())
                    .child(
                        div()
                            .flex()
                            .justify_end()
                            .gap(px(6.0))
                            .child(
                                button()
                                    .id("save-collection-cancel")
                                    .child(tr!("CANCEL"))
                                    .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                            )
                            .child(
                                button()
                                    .id("save-collection-confirm")
                                    .intent(ButtonIntent::Primary)
                                    .child(tr!("SAVE_COLLECTION_CONFIRM", "Save"))
                                    .on_click(cx.listener(|this, _, _, cx| this.submit(cx))),
                            ),
                    ),
            )
            .into_any_element()
    }
}

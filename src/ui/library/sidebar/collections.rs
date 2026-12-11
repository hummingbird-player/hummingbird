use cntp_i18n::tr;
use gpui::{
    App, AppContext, Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    StatefulInteractiveElement, StyleRefinement, Styled, Window, div, prelude::FluentBuilder, px,
};

use crate::{
    settings::SettingsGlobal,
    ui::{
        components::{
            button::{ButtonIntent, button},
            context::context,
            icons::{CROSS, FILTER_INACTIVE, PENCIL},
            menu::{menu, menu_item},
            popover::{PopoverPosition, popover},
            sidebar::{sidebar_item, sidebar_separator},
            textbox::Textbox,
        },
        library::{
            NavigationHistory, ViewSwitchMessage,
            collections::{Collections, collections, delete_collection, rename_collection},
        },
        models::Models,
        theme::Theme,
    },
};

/// The sidebar section listing saved collections, between the main views and the playlists.
pub struct CollectionList {
    collections: Entity<Collections>,
    nav_model: Entity<NavigationHistory>,
    rename_collection: Option<i64>,
    rename_input: Entity<Textbox>,
    pending_delete: Option<i64>,
}

impl CollectionList {
    pub fn new(cx: &mut App, nav_model: Entity<NavigationHistory>) -> Entity<Self> {
        cx.new(|cx| {
            let collections = collections(cx);
            cx.observe(&collections, |_: &mut Self, _, cx| cx.notify())
                .detach();
            cx.observe(&nav_model, |_, _, cx| cx.notify()).detach();
            let sidebar_collapsed = cx.global::<Models>().sidebar_collapsed.clone();
            cx.observe(&sidebar_collapsed, |_, _, cx| cx.notify())
                .detach();

            let weak_self = cx.entity().downgrade();
            let rename_input =
                Textbox::new_with_submit(cx, StyleRefinement::default(), move |cx| {
                    if let Some(entity) = weak_self.upgrade() {
                        entity.update(cx, |this, cx| this.submit_rename(cx));
                    }
                });

            Self {
                collections,
                nav_model,
                rename_collection: None,
                rename_input,
                pending_delete: None,
            }
        })
    }

    fn submit_rename(&mut self, cx: &mut Context<Self>) {
        let name = self.rename_input.read(cx).value(cx).trim().to_string();
        if name.is_empty() {
            return;
        }
        if let Some(id) = self.rename_collection.take() {
            rename_collection(cx, id, name);
        }
        self.rename_input.update(cx, |input, cx| input.reset(cx));
        cx.notify();
    }

    fn close_rename(&mut self, cx: &mut Context<Self>) {
        self.rename_collection = None;
        cx.notify();
    }
}

impl Render for CollectionList {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let items = self.collections.read(cx).list().to_vec();
        if items.is_empty() {
            return div().into_any_element();
        }

        let theme = cx.global::<Theme>();
        let collapsed = *cx.global::<Models>().sidebar_collapsed.read(cx);
        let two_column = cx
            .global::<SettingsGlobal>()
            .model
            .read(cx)
            .interface
            .two_column_library;
        let current_view = self.nav_model.read(cx).current();
        let sidebar_view = if two_column && current_view.is_detail_page() {
            self.nav_model
                .read(cx)
                .last_matching(ViewSwitchMessage::is_key_page)
                .unwrap_or(current_view)
        } else {
            current_view
        };
        let weak_entity = cx.entity().downgrade();

        let rows =
            items.into_iter().map(|collection| {
                let id = collection.id;
                let name = collection.name.clone();

                let item = sidebar_item(("main-sidebar-collection", id as u64))
                    .icon(FILTER_INACTIVE)
                    .when(!collapsed, |this| {
                        this.child(
                            div()
                                .child(name.clone())
                                .text_ellipsis()
                                .flex_shrink(1.0)
                                .overflow_x_hidden()
                                .w_full(),
                        )
                    })
                    .when(collapsed, |this| {
                        this.collapsed().collapsed_label(name.clone())
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.nav_model.update(cx, |_, cx| {
                            cx.emit(ViewSwitchMessage::Collection(id));
                        });
                    }))
                    .when(sidebar_view == ViewSwitchMessage::Collection(id), |this| {
                        this.active()
                    });

                let weak_for_rename = weak_entity.clone();
                let weak_for_close = weak_entity.clone();
                let delete_item = if self.pending_delete == Some(id) {
                    let weak = weak_entity.clone();
                    menu_item(
                        "delete_collection_confirm",
                        Some(CROSS),
                        tr!("DELETE_COLLECTION_CONFIRM", "Click again to delete"),
                        move |_, _, cx| {
                            if let Some(entity) = weak.upgrade() {
                                entity.update(cx, |this, _| this.pending_delete = None);
                            }
                            delete_collection(cx, id);
                        },
                    )
                    .text_color(theme.status_error)
                    .icon_color(theme.status_error)
                } else {
                    let weak = weak_entity.clone();
                    menu_item(
                        "delete_collection",
                        Some(CROSS),
                        tr!("DELETE_COLLECTION", "Delete collection"),
                        move |_, _, cx| {
                            if let Some(entity) = weak.upgrade() {
                                entity.update(cx, |this, cx| {
                                    this.pending_delete = Some(id);
                                    cx.notify();
                                });
                            }
                            cx.stop_propagation();
                        },
                    )
                };

                let rename_name = name.clone();
                let menu = menu()
                    .item(menu_item(
                        "rename_collection",
                        Some(PENCIL),
                        tr!("RENAME_COLLECTION", "Rename collection"),
                        move |_, window, cx| {
                            if let Some(entity) = weak_for_rename.upgrade() {
                                let name = rename_name.clone();
                                entity.update(cx, move |this, cx| {
                                    this.rename_collection = Some(id);
                                    this.rename_input.read(cx).focus_handle().focus(window, cx);
                                    this.rename_input
                                        .update(cx, move |input, cx| input.set_value(cx, name));
                                    cx.notify();
                                });
                            }
                        },
                    ))
                    .item(delete_item);

                div()
                    .relative()
                    .w_full()
                    .flex()
                    .when(collapsed, |this| this.justify_center())
                    .child(
                        context(("collection", id as usize))
                            .when(!collapsed, |this| this.w_full())
                            .with(item)
                            .on_close(move |_, cx| {
                                if let Some(entity) = weak_for_close.upgrade() {
                                    entity.update(cx, |this, cx| {
                                        if this.pending_delete.take().is_some() {
                                            cx.notify();
                                        }
                                    });
                                }
                            })
                            .child(div().bg(theme.elevated_background).child(menu)),
                    )
                    .when(self.rename_collection == Some(id), |this| {
                        let weak = weak_entity.clone();
                        this.child(
                            popover()
                                .position(PopoverPosition::RightTop)
                                .edge_offset(px(12.0))
                                .on_dismiss(move |_, cx| {
                                    if let Some(entity) = weak.upgrade() {
                                        entity.update(cx, |this, cx| this.close_rename(cx));
                                    }
                                })
                                .min_w(px(250.0))
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .on_any_mouse_down(|_, _, cx| cx.stop_propagation())
                                .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.close_rename(cx);
                                }))
                                .child(self.rename_input.clone())
                                .child(
                                    div()
                                        .flex()
                                        .justify_end()
                                        .gap(px(6.0))
                                        .child(
                                            button()
                                                .id(("cancel-rename-collection", id as u64))
                                                .child(tr!("CANCEL"))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.close_rename(cx)
                                                })),
                                        )
                                        .child(
                                            button()
                                                .id(("rename-collection", id as u64))
                                                .intent(ButtonIntent::Primary)
                                                .child(tr!("RENAME"))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.submit_rename(cx)
                                                })),
                                        ),
                                ),
                        )
                    })
            });

        div()
            .id("sidebar-collections")
            .w_full()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .when(collapsed, |this| this.items_center())
            .children(rows)
            .child(sidebar_separator())
            .into_any_element()
    }
}

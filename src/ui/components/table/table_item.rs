use std::sync::Arc;

use gpui::{prelude::FluentBuilder, *};
use indexmap::IndexMap;
use rustc_hash::FxBuildHasher;

use super::{
    OnSelectHandler,
    cell_strip::CellStrip,
    table_data::{
        Column, GridContext, RowResource, TABLE_IMAGE_COLUMN_WIDTH, TABLE_ROW_HEIGHT, TableData,
        TableDragData,
    },
};
use crate::ui::{
    app::Pool,
    components::{
        async_resource::AsyncResource,
        context::context,
        drag_drop::DragPreview,
        managed_image::managed_image,
        selection::{
            ClickOutcome, RowSelection, handle_click, library_select_on_click,
            select_for_context_menu,
        },
    },
    models::Models,
    theme::Theme,
};

#[derive(Clone)]
pub struct TableItem<T, C>
where
    T: TableData<C> + 'static,
    C: Column + 'static,
{
    context_menu_context: T::ContextMenuContext,
    index: usize,
    identifier: T::Identifier,
    row: RowResource<(T::Identifier, Vec<C>), T, T::RowState>,
    columns: Arc<IndexMap<C, f32, FxBuildHasher>>,
    on_select: Option<OnSelectHandler<T, C>>,
    selection: Option<RowSelection<T::Identifier>>,
    menu_overlay: Entity<Option<AnyView>>,
}

impl<T, C> TableItem<T, C>
where
    T: TableData<C> + 'static,
    C: Column + 'static,
{
    pub fn new(
        cx: &mut App,
        id: T::Identifier,
        index: usize,
        columns: &Entity<Arc<IndexMap<C, f32, FxBuildHasher>>>,
        on_select: Option<OnSelectHandler<T, C>>,
        selection: Option<RowSelection<T::Identifier>>,
        context_menu_context: T::ContextMenuContext,
    ) -> Entity<Self> {
        let columns_read = columns.read(cx).clone();
        let visible_columns: Vec<C> = columns_read.keys().copied().collect();
        let pool = cx.global::<Pool>().0.clone();
        let initial_id = id.clone();
        let load_row = async move {
            Ok(T::load_row(pool, initial_id, visible_columns)
                .await?
                .map(|(row, state)| (row, Arc::new(state))))
        };
        let row = AsyncResource::new(
            cx,
            (id.clone(), columns_read.keys().copied().collect()),
            load_row,
        );
        let availability = cx.global::<Models>().availability.clone();
        cx.new(|cx| {
            cx.observe(&row, |_: &mut TableItem<T, C>, _, cx| cx.notify())
                .detach();
            cx.observe(columns, |this: &mut TableItem<T, C>, m, cx| {
                this.columns = m.read(cx).clone();
                let visible_columns: Vec<C> = this.columns.keys().copied().collect();
                let projection_unchanged = {
                    let loaded_columns = &this.row.read(cx).key().1;
                    loaded_columns.len() == visible_columns.len()
                        && visible_columns
                            .iter()
                            .all(|column| loaded_columns.contains(column))
                };
                if projection_unchanged {
                    cx.notify();
                    return;
                }
                let pool = cx.global::<Pool>().0.clone();
                let id = this.identifier.clone();
                this.row.update(cx, |row, cx| {
                    let key = (id.clone(), visible_columns.clone());
                    let load_row = async move {
                        Ok(T::load_row(pool, id, visible_columns)
                            .await?
                            .map(|(row, state)| (row, Arc::new(state))))
                    };
                    row.load(cx, key, load_row);
                });
                cx.notify();
            })
            .detach();
            cx.observe(&availability, |_: &mut TableItem<T, C>, _, cx| cx.notify())
                .detach();
            if let Some(selection) = &selection {
                cx.observe(&selection.selection, |_: &mut TableItem<T, C>, _, cx| {
                    cx.notify()
                })
                .detach();
            }

            Self {
                context_menu_context,
                index,
                identifier: id,
                row,
                columns: columns_read,
                on_select,
                selection,
                menu_overlay: cx.new(|_| None),
            }
        })
    }

    pub(super) fn reload(&mut self, cx: &mut Context<Self>) {
        let id = self.identifier.clone();
        let visible_columns = self.columns.keys().copied().collect::<Vec<_>>();
        let pool = cx.global::<Pool>().0.clone();
        let key = (id.clone(), visible_columns.clone());
        let load_row = async move {
            Ok(T::load_row(pool, id, visible_columns)
                .await?
                .map(|(row, state)| (row, Arc::new(state))))
        };
        self.row.update(cx, |row, cx| {
            row.load(cx, key, load_row);
        });
        cx.notify();
    }
}

impl<T, C> Render for TableItem<T, C>
where
    T: TableData<C> + 'static,
    C: Column + 'static,
{
    fn render(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let loaded = self.row.read(cx).ready().cloned().flatten();
        let row_data = loaded.as_ref().map(|(row, _)| row.clone());
        let data = loaded.as_ref().map(|(row, row_state)| {
            self.columns
                .keys()
                .map(|column| row.get_column(cx, *column, row_state))
                .collect::<Vec<_>>()
        });
        let image_key = row_data.as_ref().and_then(|row| row.get_full_image_key());
        let is_available = loaded
            .as_ref()
            .is_some_and(|(row, row_state)| row.is_available(cx, row_state));
        let is_loaded = loaded.is_some();
        let menu_context = self.context_menu_context.clone();
        let menu_rows = loaded.clone();
        let theme = cx.global::<Theme>();
        let menu_bg = theme.elevated_background;
        let index = self.index;
        let selection = self.selection.clone();
        let is_selected = selection
            .as_ref()
            .is_some_and(|selection| selection.selection.read(cx).contains(index));
        let multi_ids = selection
            .as_ref()
            .and_then(|selection| selection.multi_ids(index, cx));
        let drag_data = if is_available {
            row_data.as_ref().and_then(|row| {
                multi_ids
                    .as_deref()
                    .and_then(|ids| row.get_multi_drag_data(ids))
                    .or_else(|| row.get_drag_data())
            })
        } else {
            None
        };
        let is_clickable = self.on_select.is_some() || selection.is_some();

        let mut row = div()
            .w_full()
            .h(px(TABLE_ROW_HEIGHT))
            .flex()
            .id(self.index)
            .bg(theme.list_item)
            .when(self.index % 2 == 1, |this| {
                this.bg(theme.list_item_alternate)
            })
            .when(is_selected, |this| {
                this.bg(theme.list_item_selected_for(self.index))
            })
            .when(is_clickable, {
                let row_data = row_data.clone();
                let on_select = self.on_select.clone();
                let selection = selection.clone();
                move |div| match row_data {
                    Some(row_data) if is_available => div
                        .on_click(move |ev, _, cx| {
                            let outcome = match &selection {
                                Some(selection) => handle_click(
                                    &selection.selection,
                                    index,
                                    ev,
                                    library_select_on_click(cx),
                                    None,
                                    cx,
                                ),
                                None => ClickOutcome::Open,
                            };
                            if outcome == ClickOutcome::Open
                                && let Some(on_select) = &on_select
                            {
                                on_select(cx, &row_data.get_table_id())
                            }
                        })
                        .cursor_pointer()
                        .when(!is_selected, |div| {
                            div.hover(|this| this.bg(theme.list_item_hover))
                        })
                        .active(|this| this.bg(theme.list_item_active)),
                    Some(_) => div.cursor_default().opacity(0.5),
                    None => div,
                }
            })
            .when(!is_clickable && is_loaded && !is_available, |this| {
                this.opacity(0.5)
            })
            .on_aux_click({
                let row_data = row_data.clone();
                let selection = selection.clone();
                move |ev, window, cx| {
                    if ev.is_right_click()
                        && is_available
                        && let Some(selection) = &selection
                    {
                        select_for_context_menu(&selection.selection, index, cx);
                    }
                    if let Some(row_data) = row_data.as_ref()
                        && ev.is_middle_click()
                    {
                        row_data.handle_middle_mouse(window, cx, GridContext::Table);
                    }
                }
            });

        row = match drag_data {
            Some(TableDragData::Track(track_data)) => {
                let display_name = track_data.display_name.clone();
                row.on_drag(track_data, move |_, _, _, cx| {
                    DragPreview::new(cx, display_name.clone())
                })
            }
            Some(TableDragData::Album(album_data)) => {
                let display_name = album_data.display_name.clone();
                row.on_drag(album_data, move |_, _, _, cx| {
                    DragPreview::new(cx, display_name.clone())
                })
            }
            None => row,
        };

        if T::has_images() {
            row = row.child(
                div()
                    .w(px(TABLE_IMAGE_COLUMN_WIDTH))
                    .h(px(TABLE_ROW_HEIGHT))
                    .text_sm()
                    .pl(px(9.0))
                    .flex_shrink_0()
                    .text_ellipsis()
                    //.border_r_1()
                    .border_color(theme.border_color)
                    .flex()
                    .child(
                        div()
                            .m_auto()
                            .w(px(22.0))
                            .h(px(22.0))
                            .rounded(px(3.0))
                            .when(is_loaded, |div| div.bg(theme.album_art_background))
                            .when_some(image_key, |div, key| {
                                div.child(
                                    managed_image(("table-item-art", self.index), key)
                                        .target_logical_px(22.0)
                                        .w(px(22.0))
                                        .h(px(22.0))
                                        .rounded(px(3.0))
                                        .thumb(),
                                )
                            }),
                    ),
            );
        }

        if let Some(data) = data {
            row = row.child(CellStrip::new(
                self.columns.clone(),
                data,
                T::has_images(),
                theme.text_secondary,
            ));
        }

        let Some((menu_row, row_state)) = menu_rows else {
            return row.into_any_element();
        };

        let menu_overlay = self.menu_overlay.clone();
        let menu = context(self.index)
            .w_full()
            .h(px(TABLE_ROW_HEIGHT))
            .with(row)
            .try_menu_on_open(move |window, cx| {
                row_context_menu(
                    &menu_row,
                    &row_state,
                    selection.as_ref(),
                    index,
                    &menu_context,
                    GridContext::Table,
                    window,
                    cx,
                )
                .map(|(menu, overlay)| {
                    menu_overlay.update(cx, |current, _| *current = overlay);
                    div().bg(menu_bg).child(menu).into_any_element()
                })
            });

        match self.menu_overlay.read(cx).clone() {
            Some(overlay) => div().w_full().child(menu).child(overlay).into_any_element(),
            None => menu.into_any_element(),
        }
    }
}

/// Builds the context menu for a row: the multi-row menu when the row is part of a multi-row
/// selection (and the table provides one), otherwise the row's own menu.
#[allow(clippy::too_many_arguments)]
pub(super) fn row_context_menu<T, C>(
    row: &Arc<T>,
    row_state: &T::RowState,
    selection: Option<&RowSelection<T::Identifier>>,
    index: usize,
    menu_context: &T::ContextMenuContext,
    grid_context: GridContext,
    window: &mut Window,
    cx: &mut App,
) -> Option<(AnyElement, Option<AnyView>)>
where
    T: TableData<C> + 'static,
    C: Column + 'static,
{
    if let Some(ids) = selection.and_then(|selection| selection.multi_ids(index, cx))
        && let Some(menu) = T::get_multi_context_menu(ids, window, cx, menu_context)
    {
        return Some(menu);
    }
    row.get_context_menu(window, cx, menu_context, grid_context, row_state)
}

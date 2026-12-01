use std::sync::Arc;

use gpui::{prelude::FluentBuilder, *};

use super::{
    OnSelectHandler,
    table_data::{Column, GridContext, RowResource, TableData, TableDragData},
    table_item::row_context_menu,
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
pub struct GridItem<T, C>
where
    T: TableData<C> + 'static,
    C: Column + 'static,
{
    context_menu_context: T::ContextMenuContext,
    grid_context: GridContext,
    row: RowResource<T::Identifier, T, T::RowState>,
    id: ElementId,
    index: usize,
    on_select: Option<OnSelectHandler<T, C>>,
    selection: Option<RowSelection<T::Identifier>>,
    image_target: Option<Pixels>,
    menu_overlay: Entity<Option<AnyView>>,
}

impl<T, C> GridItem<T, C>
where
    T: TableData<C> + 'static,
    C: Column + 'static,
{
    pub fn new(
        cx: &mut App,
        id: T::Identifier,
        index: usize,
        on_select: Option<OnSelectHandler<T, C>>,
        selection: Option<RowSelection<T::Identifier>>,
        context_menu_context: T::ContextMenuContext,
        context: GridContext,
    ) -> Entity<Self> {
        let pool = cx.global::<Pool>().0.clone();
        let key = id.clone();
        let load_row = async move {
            Ok(T::load_row(pool, id, Vec::new())
                .await?
                .map(|(row, state)| (row, Arc::new(state))))
        };
        let row = AsyncResource::new(cx, key, load_row);
        let availability = cx.global::<Models>().availability.clone();

        cx.new(|cx| {
            cx.observe(&row, |_: &mut GridItem<T, C>, _, cx| cx.notify())
                .detach();
            cx.observe(&availability, |_: &mut GridItem<T, C>, _, cx| cx.notify())
                .detach();
            if let Some(selection) = &selection {
                cx.observe(&selection.selection, |_: &mut GridItem<T, C>, _, cx| {
                    cx.notify()
                })
                .detach();
            }

            Self {
                context_menu_context,
                grid_context: context,
                row,
                id: ("grid-item", index).into(),
                index,
                on_select,
                selection,
                image_target: None,
                menu_overlay: cx.new(|_| None),
            }
        })
    }

    pub fn set_image_target(&mut self, target: Pixels, cx: &mut Context<Self>) {
        if self.image_target != Some(target) {
            self.image_target = Some(target);
            cx.notify();
        }
    }

    pub(super) fn reload(&mut self, cx: &mut Context<Self>) {
        let id = self.row.read(cx).key().clone();
        let key = id.clone();
        let pool = cx.global::<Pool>().0.clone();
        let load_row = async move {
            Ok(T::load_row(pool, id, Vec::new())
                .await?
                .map(|(row, state)| (row, Arc::new(state))))
        };
        self.row.update(cx, |row, cx| {
            row.load(cx, key, load_row);
        });
        cx.notify();
    }
}

impl<T, C> Render for GridItem<T, C>
where
    T: TableData<C> + 'static,
    C: Column + 'static,
{
    fn render(&mut self, _window: &mut Window, cx: &mut Context<'_, Self>) -> impl IntoElement {
        let loaded = self.row.read(cx).ready().cloned().flatten();
        let row_data = loaded.as_ref().map(|(row, _)| row.clone());
        let is_available = loaded
            .as_ref()
            .is_some_and(|(row, row_state)| row.is_available(cx, row_state));
        let (primary_text, secondary_text) = row_data
            .as_ref()
            .and_then(|row| row.get_grid_content_for(cx, self.grid_context))
            .unwrap_or(("".into(), None));
        let image_key = row_data.as_ref().and_then(|row| row.get_full_image_key());
        let is_loaded = loaded.is_some();
        // Menus are built only when one opens; see TableItem::render for why this matters.
        let menu_context = self.context_menu_context.clone();
        let theme = cx.global::<Theme>();
        let menu_bg = theme.elevated_background;
        let grid_context = self.grid_context;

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

        let mut container = div()
            .w_full()
            .h_full()
            .flex()
            .flex_col()
            .p(px(8.0))
            .rounded_lg()
            .id(self.id.clone())
            .when(is_selected, |this| this.bg(theme.list_item_selected))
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
                            div.hover(|this| this.bg(theme.nav_button_hover))
                        })
                        .active(|this| this.bg(theme.nav_button_active)),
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

        container = match drag_data {
            Some(TableDragData::Track(track_data)) => {
                let display_name = track_data.display_name.clone();
                container.on_drag(track_data, move |_, _, _, cx| {
                    DragPreview::new(cx, display_name.clone())
                })
            }
            Some(TableDragData::Album(album_data)) => {
                let display_name = album_data.display_name.clone();
                container.on_drag(album_data, move |_, _, _, cx| {
                    DragPreview::new(cx, display_name.clone())
                })
            }
            None => container,
        };

        let mut img_container = div()
            .w_full()
            .flex_1()
            .rounded(px(6.0))
            .when(is_loaded, |div| div.bg(theme.album_art_background))
            .overflow_hidden();

        if let Some(key) = image_key {
            let mut image = managed_image((self.id.clone(), "grid_image"), key)
                .w_full()
                .h_full()
                .aspect_square()
                .rounded(px(6.0))
                .object_fit(ObjectFit::Fill);
            if let Some(target) = self.image_target {
                image = image.target_logical_px(target.into());
            }
            img_container = img_container.child(image);
        }

        let content = container
            .child(img_container)
            .child(
                div()
                    .mt(px(8.0))
                    .w_full()
                    .text_sm()
                    .font_weight(FontWeight::BOLD)
                    .text_ellipsis()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(primary_text),
            )
            .when_some(secondary_text, |this, secondary| {
                this.child(
                    gpui::div()
                        .w_full()
                        .text_xs()
                        .text_color(theme.text_secondary)
                        .text_ellipsis()
                        .overflow_hidden()
                        .child(secondary),
                )
            });

        let Some((row_data, row_state)) = loaded else {
            return content.into_any_element();
        };

        let menu_overlay = self.menu_overlay.clone();
        let menu = context(self.id.clone())
            .w_full()
            .h_full()
            .with(content)
            .try_menu_on_open(move |window, cx| {
                row_context_menu(
                    &row_data,
                    &row_state,
                    selection.as_ref(),
                    index,
                    &menu_context,
                    grid_context,
                    window,
                    cx,
                )
                .map(|(menu, overlay)| {
                    menu_overlay.update(cx, |current, _| *current = overlay);
                    div().bg(menu_bg).child(menu).into_any_element()
                })
            });

        match self.menu_overlay.read(cx).clone() {
            Some(overlay) => div()
                .size_full()
                .child(menu)
                .child(overlay)
                .into_any_element(),
            None => menu.into_any_element(),
        }
    }
}

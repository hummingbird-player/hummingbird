use std::rc::Rc;

use gpui::{prelude::FluentBuilder, *};

use super::filter::FilterState;

use crate::{
    library::{
        scan::ScanEvent,
        types::{Album, table::AlbumColumn},
    },
    ui::{
        components::table::{Table, TableEvent, table_data::TABLE_MAX_WIDTH},
        library::{context_menus::AlbumContextMenuContext, table_view_header::TableViewHeader},
        models::Models,
    },
};

use super::ViewSwitchMessage;

#[derive(Clone)]
pub struct AlbumView {
    table: Entity<Table<Album, AlbumColumn>>,
    table_view_header: Entity<TableViewHeader<Album, AlbumColumn>>,
}

impl AlbumView {
    pub(super) fn new(
        cx: &mut App,
        view_switch_model: Entity<super::NavigationHistory>,
        initial_scroll_offset: Option<f32>,
        filter_state: Option<Entity<FilterState>>,
    ) -> Entity<Self> {
        cx.new(|cx| {
            let state = cx.global::<Models>().scan_state.clone();

            let table_settings = cx.global::<Models>().table_settings.clone();
            let initial_settings = table_settings
                .read(cx)
                .get(Table::<Album, AlbumColumn>::get_table_key())
                .cloned();

            let handler_model = view_switch_model.clone();
            let handler = Rc::new(move |cx: &mut App, id: &u32| {
                handler_model.update(cx, |_, cx| {
                    cx.emit(ViewSwitchMessage::Release(*id as i64, None))
                })
            });

            let table = Table::new(
                cx,
                Some(handler),
                AlbumContextMenuContext::default(),
                initial_scroll_offset,
                initial_settings.as_ref(),
                filter_state,
            );

            let table_clone = table.clone();

            cx.observe(&state, move |_: &mut AlbumView, e, cx| {
                let value = e.read(cx);
                match value {
                    ScanEvent::ScanCompleteIdle
                    | ScanEvent::ScanCompleteWatching
                    | ScanEvent::TargetedRescanComplete => {
                        table_clone.update(cx, |_, cx| cx.emit(TableEvent::NewRows));
                    }
                    ScanEvent::ScanProgress { current, .. } if current % 100 == 0 => {
                        table_clone.update(cx, |_, cx| cx.emit(TableEvent::NewRows));
                    }
                    _ => {}
                }
            })
            .detach();

            AlbumView {
                table_view_header: TableViewHeader::new(cx, table.clone()),
                table,
            }
        })
    }

    pub fn get_scroll_offset(&self, cx: &App) -> f32 {
        self.table.read(cx).get_scroll_offset(cx)
    }
}

impl Render for AlbumView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings = cx
            .global::<crate::settings::SettingsGlobal>()
            .model
            .read(cx);
        let full_width = settings.interface.effective_full_width();

        div()
            .flex()
            .flex_col()
            .w_full()
            .h_full()
            .when(!full_width, |this: Div| this.max_w(px(TABLE_MAX_WIDTH)))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .w_full()
                    .h_full()
                    .child(self.table_view_header.clone())
                    .child(self.table.clone()),
            )
    }
}

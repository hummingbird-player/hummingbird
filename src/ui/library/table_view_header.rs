use gpui::{prelude::FluentBuilder, *};

use crate::ui::{
    components::{
        icons::{FILTER, FILTER_INACTIVE, GRID, GRID_INACTIVE, LIST, LIST_INACTIVE},
        nav_button::nav_button,
        table::table_data::TableData,
        table::{Table, TableViewMode},
        tooltip::build_tooltip,
    },
    library::{
        collections::{collection, collections},
        library_view_header::LibraryViewHeader,
    },
    theme::Theme,
};

use cntp_i18n::tr;

pub struct TableViewHeader<T, C>
where
    T: TableData<C> + 'static,
    C: crate::ui::components::table::table_data::Column + 'static,
{
    table: Entity<Table<T, C>>,
}

impl<T, C> TableViewHeader<T, C>
where
    T: TableData<C> + 'static,
    C: crate::ui::components::table::table_data::Column + 'static,
{
    pub fn new(cx: &mut App, table: Entity<Table<T, C>>) -> Entity<Self> {
        cx.new(|cx| {
            let view_mode = table.read(cx).view_mode_model();
            cx.observe(&view_mode, |_, _, cx| cx.notify()).detach();
            if let Some(filter_state) = table.read(cx).filter_state() {
                cx.observe(&filter_state, |_, _, cx| cx.notify()).detach();
                if filter_state.read(cx).collection.is_some() {
                    // the collection's name is the title
                    let collections = collections(cx);
                    cx.observe(&collections, |_, _, cx| cx.notify()).detach();
                }
            }
            Self { table }
        })
    }
}

impl<T, C> Render for TableViewHeader<T, C>
where
    T: TableData<C> + 'static,
    C: crate::ui::components::table::table_data::Column + 'static,
{
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<Theme>();

        let table_ref = self.table.clone();
        let right = if T::supports_grid_view() {
            let view_mode = table_ref.read(cx).get_view_mode(cx);
            let is_grid = view_mode == TableViewMode::Grid;
            let nav_button_pressed = theme.nav_button_pressed;
            let nav_button_pressed_border = theme.nav_button_pressed_border;
            let table_for_list = table_ref.clone();
            let table_for_grid = table_ref.clone();

            Some(
                div()
                    .flex()
                    .items_center()
                    .child(
                        nav_button("list_toggle", if !is_grid { LIST } else { LIST_INACTIVE })
                            .on_click(move |_, _, cx| {
                                table_for_list.update(cx, |t, cx| {
                                    t.set_view_mode(TableViewMode::List, cx);
                                });
                            })
                            .when(!is_grid, |this| {
                                this.bg(nav_button_pressed)
                                    .border_color(nav_button_pressed_border)
                            })
                            .tooltip(build_tooltip(tr!("LIST_VIEW", "List View"))),
                    )
                    .child(
                        nav_button("grid_toggle", if is_grid { GRID } else { GRID_INACTIVE })
                            .on_click(move |_, _, cx| {
                                table_for_grid.update(cx, |t, cx| {
                                    t.set_view_mode(TableViewMode::Grid, cx);
                                });
                            })
                            .when(is_grid, |this| {
                                this.bg(nav_button_pressed)
                                    .border_color(nav_button_pressed_border)
                            })
                            .tooltip(build_tooltip(tr!("GRID_VIEW", "Grid View"))),
                    ),
            )
        } else {
            None
        };

        let filter = table_ref.read(cx).filter_state().map(|filter_state| {
            let (open, active) = {
                let state = filter_state.read(cx);
                (state.open, state.active_count() > 0)
            };
            let tooltip = if active {
                tr!("FILTERS_ACTIVE_TOOLTIP", "Filters (active)")
            } else {
                tr!("FILTERS_TOOLTIP", "Filters")
            };

            div()
                .relative()
                .child(
                    nav_button(
                        "filter_toggle",
                        if open || active {
                            FILTER
                        } else {
                            FILTER_INACTIVE
                        },
                    )
                    .on_click(move |_, _, cx| {
                        filter_state.update(cx, |state, cx| {
                            state.open = !state.open;
                            cx.notify();
                        });
                    })
                    .when(open, |this| {
                        this.bg(theme.nav_button_pressed)
                            .border_color(theme.nav_button_pressed_border)
                    })
                    .tooltip(build_tooltip(tooltip)),
                )
                // marks filters that stay applied while the sidebar is hidden
                .when(active && !open, |this| {
                    this.child(
                        div()
                            .absolute()
                            .top(px(4.0))
                            .right(px(4.0))
                            .size(px(6.0))
                            .rounded_full()
                            .bg(theme.button_primary),
                    )
                })
        });

        let title = table_ref
            .read(cx)
            .filter_state()
            .and_then(|state| state.read(cx).collection)
            .and_then(|id| collection(cx, id))
            .map(|collection| collection.name)
            .unwrap_or_else(Table::<T, C>::get_table_name);

        LibraryViewHeader::new(title)
            .when_some(filter, |header, controls| header.right(controls))
            .when_some(right, |header, controls| header.right(controls))
    }
}

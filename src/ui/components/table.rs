mod cell_strip;
mod column_resize_handle;
pub mod grid_item;
pub mod table_data;

mod table_body;
mod table_column_header;
mod table_item;

use std::{ops::Range, rc::Rc, sync::Arc, time::Duration};

use crate::{
    library::db::{EntityTerm, LibraryFilter, SortDirection},
    settings::{
        SettingsGlobal,
        interface::clamp_grid_min_item_width,
        storage::{TableSettings, TableSortSetting, TableViewModeSetting},
    },
    ui::{
        app::Pool,
        components::{
            async_resource::AsyncResource,
            button::button,
            context::context,
            drag_drop::DragPreview,
            icons::{CHEVRON_DOWN, CHEVRON_UP, SELECTOR, icon},
            menu::{menu, menu_check_item},
            scrollbar::{ScrollbarAxis, floating_scrollbar},
            selection::{ClearSelectionOnClickOutside, ListSelection, RowSelection},
            table::table_data::TABLE_HEADER_HEIGHT,
            uniform_grid::uniform_grid,
        },
        library::filter::{
            FILTER_SIDEBAR_MARGIN, FILTER_SIDEBAR_WIDTH, FilterSidebar, FilterState,
            filter_state_for,
        },
        models::{Models, PlaylistEvent},
        theme::Theme,
        util::{create_or_retrieve_view, prune_views_keyed},
    },
};
use cntp_i18n::tr;
use column_resize_handle::column_resize_handle;
use gpui::{prelude::FluentBuilder, *};
use indexmap::IndexMap;
use rustc_hash::{FxBuildHasher, FxHashMap};
use table_body::TableBody;
use table_column_header::TableColumnHeader;
use table_data::{
    Column, ColumnReorderDrag, GridContext, TABLE_IMAGE_COLUMN_WIDTH, TableData, TableSort,
};
use table_item::TableItem;

type RowMap<T, C> = FxHashMap<usize, Entity<TableItem<T, C>>>;

const LIST_PREFETCH_ITEMS: usize = 5;

/// How long filter edits settle before the rows are queried again, so that dragging a range
/// slider or typing doesn't query the database on every change.
const FILTER_RELOAD_DELAY: Duration = Duration::from_millis(150);

/// How far past the visible rows the list loads rows.
fn prefetch_margin(viewport_rows: usize, movement: usize) -> usize {
    movement.clamp(LIST_PREFETCH_ITEMS, viewport_rows.max(LIST_PREFETCH_ITEMS))
}

/// All rows the list keeps cached and loading for a visible range.
fn list_prefetch_range(visible: Range<usize>, item_count: usize, margin: usize) -> Range<usize> {
    visible.start.saturating_sub(margin)..visible.end.saturating_add(margin).min(item_count)
}

#[allow(type_alias_bounds)]
type ItemListResource<T, C>
where
    C: Column,
    T: TableData<C>,
= Entity<AsyncResource<Option<TableSort<C>>, Arc<Vec<T::Identifier>>>>;

#[allow(type_alias_bounds)]
pub type OnSelectHandler<T, C>
where
    C: Column,
    T: TableData<C>,
= Rc<dyn Fn(&mut App, &T::Identifier) + 'static>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TableViewMode {
    List,
    Grid,
}

pub struct Table<T, C>
where
    T: TableData<C> + 'static,
    C: Column + 'static,
{
    context_menu_context: T::ContextMenuContext,
    columns: Entity<Arc<IndexMap<C, f32, FxBuildHasher>>>,
    // preserves hidden column widths, even if not shown
    hidden_column_widths: Entity<FxHashMap<C, f32>>,
    views: Entity<RowMap<T, C>>,
    rendered_keys: Entity<Option<Vec<usize>>>,
    /// Start of the visible range during the previous render pass, used to size the prefetch margin.
    previous_list_start: Entity<Option<usize>>,

    grid_views: Entity<FxHashMap<usize, Entity<grid_item::GridItem<T, C>>>>,
    view_mode: Entity<TableViewMode>,
    grid_scroll_handle: UniformListScrollHandle,

    items: ItemListResource<T, C>,
    /// Identifier snapshot used to retain cached row views across list refetches.
    applied_items: Option<Arc<Vec<T::Identifier>>>,
    sort_method: Entity<Option<TableSort<C>>>,
    on_select: Option<OnSelectHandler<T, C>>,
    /// Selected rows, as indices into `items`.
    selection: Entity<ListSelection>,
    row_selection: RowSelection<T::Identifier>,
    list_vertical_scroll_handle: UniformListScrollHandle,
    list_horizontal_scroll_handle: ScrollHandle,
    header: Entity<TableColumnHeader<T, C>>,
    body: Entity<TableBody<T, C>>,
    filter_state: Option<Entity<FilterState>>,
    filter_sidebar: Option<Entity<FilterSidebar>>,
    /// The filter used by the current (or pending) row query.
    applied_filter: LibraryFilter,
    filter_reload: Option<Task<()>>,
}

pub enum TableEvent {
    NewRows,
}

impl<T, C> EventEmitter<TableEvent> for Table<T, C>
where
    T: TableData<C>,
    C: Column + 'static,
{
}

impl<T, C> Table<T, C>
where
    T: TableData<C> + 'static,
    C: Column + 'static,
{
    /// Creates a table. With `filter_state`, it is filtered by that state instead of the
    /// table's shared filters (used by collections).
    pub fn new(
        cx: &mut App,
        on_select: Option<OnSelectHandler<T, C>>,
        context_menu_context: T::ContextMenuContext,
        initial_scroll_offset: Option<f32>,
        initial_settings: Option<&TableSettings>,
        filter_state: Option<Entity<FilterState>>,
    ) -> Entity<Self> {
        cx.new(|cx| {
            let (initial_columns, initial_hidden) =
                Self::build_columns_from_settings(initial_settings);

            let columns = cx.new(|_| Arc::new(initial_columns));
            let hidden_column_widths = cx.new(|_| initial_hidden);
            let views = cx.new(|_| FxHashMap::default());
            let rendered_keys = cx.new(|_| None);
            let previous_list_start = cx.new(|_| None);

            let grid_views = cx.new(|_| FxHashMap::default());
            let initial_view_mode = match initial_settings.map(|s| s.view_mode) {
                Some(TableViewModeSetting::Grid) => TableViewMode::Grid,
                _ => TableViewMode::List,
            };
            let view_mode = cx.new(|_| initial_view_mode);
            let grid_scroll_handle = UniformListScrollHandle::new();

            let sort_method = cx.new(|_| {
                initial_settings
                    .and_then(Self::sort_from_settings)
                    .or_else(T::default_sort)
            });
            let initial_sort = *sort_method.read(cx);
            let list_vertical_scroll_handle = UniformListScrollHandle::new();
            let list_horizontal_scroll_handle = ScrollHandle::new();
            let filter_state = filter_state.or_else(|| {
                (!T::filter_fields().is_empty())
                    .then(|| filter_state_for(cx, T::get_table_key(), T::filter_fields()))
            });
            let applied_filter = filter_state
                .as_ref()
                .map(|state| state.read(cx).query())
                .unwrap_or_default();
            let filter_sidebar = filter_state
                .clone()
                .map(|state| FilterSidebar::new(cx, state));

            let pool = cx.global::<Pool>().0.clone();
            let initial_filter = applied_filter.clone();
            let items = AsyncResource::new(cx, initial_sort, async move {
                Ok(Arc::new(
                    T::load_rows(pool, initial_sort, initial_filter).await?,
                ))
            });

            if let Some(offset) = initial_scroll_offset {
                list_vertical_scroll_handle
                    .0
                    .borrow()
                    .base_handle
                    .set_offset(gpui::Point {
                        x: px(0.0),
                        y: px(-offset),
                    });

                grid_scroll_handle
                    .0
                    .borrow()
                    .base_handle
                    .set_offset(gpui::Point {
                        x: px(0.0),
                        y: px(-offset),
                    });
            }

            cx.observe(&items, |this: &mut Table<T, C>, items, cx| {
                if let Some(next_items) = items.read(cx).ready().cloned() {
                    let previous_items = this.applied_items.replace(next_items.clone());
                    this.refresh_cached_rows(
                        previous_items.as_deref().map(Vec::as_slice),
                        next_items.as_slice(),
                        cx,
                    );
                }
                cx.notify();
            })
            .detach();

            cx.observe(&sort_method, |this: &mut Table<T, C>, _, cx| {
                this.save_settings(cx);
                this.reload_rows(cx);
            })
            .detach();

            cx.observe(&columns, |this: &mut Table<T, C>, _, cx| {
                this.save_settings(cx);

                cx.notify();
            })
            .detach();

            cx.observe(&view_mode, |this: &mut Table<T, C>, _, cx| {
                this.save_settings(cx);

                cx.notify();
            })
            .detach();

            if let Some(filter_state) = &filter_state {
                cx.observe(filter_state, |this: &mut Table<T, C>, state, cx| {
                    let filter = state.read(cx).query();
                    if filter != this.applied_filter {
                        this.applied_filter = filter;
                        this.filter_reload = Some(cx.spawn(async move |this, cx| {
                            cx.background_executor().timer(FILTER_RELOAD_DELAY).await;
                            this.update(cx, |this, cx| {
                                this.filter_reload = None;
                                this.scroll_to_top();
                                this.reload_rows(cx);
                            })
                            .ok();
                        }));
                    }
                    // the sidebar may have been shown or hidden
                    cx.notify();
                })
                .detach();
            }

            let playlist_tracker = cx.global::<Models>().playlist_tracker.clone();
            cx.subscribe(
                &playlist_tracker,
                |this: &mut Table<T, C>, _, event: &PlaylistEvent, cx| {
                    let (PlaylistEvent::PlaylistUpdated(id) | PlaylistEvent::PlaylistDeleted(id)) =
                        event;
                    let affected =
                        this.applied_filter
                            .playlists
                            .values
                            .iter()
                            .any(|term| match term {
                                EntityTerm::Id(playlist_id) => playlist_id == id,
                                EntityTerm::Pattern(_) => true,
                            });
                    if affected {
                        this.reload_rows(cx);
                    }
                },
            )
            .detach();

            cx.subscribe(&cx.entity(), |this, _, event, cx| match event {
                TableEvent::NewRows => {
                    this.reload_rows(cx);
                }
            })
            .detach();

            let table = cx.entity().downgrade();
            let header = TableColumnHeader::new(cx, table.clone(), &columns, &sort_method);
            let body = TableBody::new(cx, table.clone(), &columns, &items, &view_mode);

            let selection = ListSelection::new(cx);
            let row_selection = RowSelection::new(
                selection.clone(),
                Rc::new(move |cx: &App| {
                    let Some(table) = table.upgrade() else {
                        return Vec::new();
                    };
                    let table = table.read(cx);
                    let Some(items) = table.items.read(cx).ready() else {
                        return Vec::new();
                    };
                    table
                        .selection
                        .read(cx)
                        .indices()
                        .into_iter()
                        .filter_map(|index| items.get(index).cloned())
                        .collect()
                }),
            );

            Self {
                context_menu_context,
                columns,
                hidden_column_widths,
                views,
                rendered_keys,
                previous_list_start,
                grid_views,
                view_mode,
                grid_scroll_handle,
                items,
                applied_items: None,
                sort_method,
                on_select,
                selection,
                row_selection,
                list_vertical_scroll_handle,
                list_horizontal_scroll_handle,
                header,
                body,
                filter_state,
                filter_sidebar,
                applied_filter,
                filter_reload: None,
            }
        })
    }

    /// The table's filter state, if it supports filtering.
    pub fn filter_state(&self) -> Option<Entity<FilterState>> {
        self.filter_state.clone()
    }

    /// The filter currently restricting the table's rows.
    pub fn filter(&self) -> LibraryFilter {
        self.applied_filter.clone()
    }

    fn is_filter_sidebar_open(&self, cx: &App) -> bool {
        self.filter_state
            .as_ref()
            .is_some_and(|state| state.read(cx).open)
    }

    fn scroll_to_top(&self) {
        let top = gpui::Point::default();
        self.list_vertical_scroll_handle
            .0
            .borrow()
            .base_handle
            .set_offset(top);
        self.grid_scroll_handle
            .0
            .borrow()
            .base_handle
            .set_offset(top);
    }

    fn save_settings(&self, cx: &mut Context<Self>) {
        let settings = self.get_settings(cx);
        let table_settings_model = cx.global::<Models>().table_settings.clone();
        table_settings_model.update(cx, |map, _| {
            map.insert(T::get_table_key().to_string(), settings);
        });
    }

    fn sort_from_settings(settings: &TableSettings) -> Option<TableSort<C>> {
        let sort = settings.sort.as_ref()?;
        Some(TableSort {
            column: C::from_ident(&sort.column)?,
            direction: sort.direction,
        })
    }

    fn refresh_cached_rows(
        &mut self,
        previous_items: Option<&[T::Identifier]>,
        next_items: &[T::Identifier],
        cx: &mut Context<Self>,
    ) {
        // keeps existing rows to prevent flickering
        let same_item = |index: usize| {
            previous_items
                .and_then(|items| items.get(index))
                .zip(next_items.get(index))
                .is_some_and(|(previous, next)| previous == next)
        };

        let cached_list_views = self
            .views
            .read(cx)
            .iter()
            .filter(|(index, _)| same_item(**index))
            .map(|(_, view)| view.clone())
            .collect::<Vec<_>>();
        self.views
            .update(cx, |views, _| views.retain(|index, _| same_item(*index)));

        let cached_grid_views = self
            .grid_views
            .read(cx)
            .iter()
            .filter(|(index, _)| same_item(**index))
            .map(|(_, view)| view.clone())
            .collect::<Vec<_>>();
        self.grid_views
            .update(cx, |views, _| views.retain(|index, _| same_item(*index)));

        let row_set_changed = previous_items.is_none_or(|items| items != next_items);
        if let Some(previous_items) = previous_items
            && row_set_changed
        {
            self.selection.update(cx, |selection, cx| {
                selection.remap(previous_items, next_items, cx)
            });
        }
        if row_set_changed {
            self.rendered_keys.update(cx, |keys, _| *keys = None);
            self.previous_list_start
                .update(cx, |start, _| *start = None);
        }

        for view in cached_list_views {
            view.update(cx, |view, cx| view.reload(cx));
        }
        for view in cached_grid_views {
            view.update(cx, |view, cx| view.reload(cx));
        }
    }

    fn reload_rows(&mut self, cx: &mut Context<Self>) {
        let sort = *self.sort_method.read(cx);
        let filter = self.applied_filter.clone();
        let pool = cx.global::<Pool>().0.clone();

        self.items.update(cx, |items, cx| {
            items.load(cx, sort, async move {
                Ok(Arc::new(T::load_rows(pool, sort, filter).await?))
            });
        });
        cx.notify();
    }

    pub fn get_scroll_offset(&self, cx: &App) -> f32 {
        let offset = match *self.view_mode.read(cx) {
            TableViewMode::List => self
                .list_vertical_scroll_handle
                .0
                .borrow()
                .base_handle
                .offset(),
            TableViewMode::Grid => self.grid_scroll_handle.0.borrow().base_handle.offset(),
        };
        (-offset.y).into()
    }

    pub fn get_view_mode(&self, cx: &App) -> TableViewMode {
        *self.view_mode.read(cx)
    }

    pub fn view_mode_model(&self) -> Entity<TableViewMode> {
        self.view_mode.clone()
    }

    pub fn set_view_mode(&mut self, view_mode: TableViewMode, cx: &mut App) {
        if view_mode == TableViewMode::List && self.get_view_mode(cx) == TableViewMode::Grid {
            // Grid items own keyed image state. Drop them when leaving the grid instead of
            // retaining the last viewport until the table itself is destroyed.
            self.grid_views.update(cx, |views, _| views.clear());
        }

        self.view_mode.update(cx, |mode, cx| {
            *mode = view_mode;
            cx.notify();
        });
    }

    /// The current sort selection (if there is one).
    pub fn get_sort(&self, cx: &App) -> Option<TableSort<C>> {
        *self.sort_method.read(cx)
    }

    pub fn toggle_column(&mut self, column: C, cx: &mut App) {
        if self.columns.read(cx).contains_key(&column) {
            self.hide_column(column, cx);
        } else {
            self.show_column(column, cx);
        }
    }

    pub fn hide_column(&mut self, column: C, cx: &mut App) {
        if !column.is_hideable() {
            return;
        }

        let width = self.columns.read(cx).get(&column).copied();
        if let Some(w) = width {
            self.hidden_column_widths.update(cx, |map, _| {
                map.insert(column, w);
            });
        }

        self.columns.update(cx, |cols, cx| {
            let mut new_cols = (**cols).clone();
            new_cols.shift_remove(&column);
            *cols = Arc::new(new_cols);
            cx.notify();
        });
    }

    pub fn show_column(&mut self, column: C, cx: &mut App) {
        // use the previous col widths if available
        let available_columns = T::available_columns();
        let width = self
            .hidden_column_widths
            .read(cx)
            .get(&column)
            .copied()
            .or_else(|| available_columns.get(&column).copied())
            .unwrap_or(100.0);

        // insert based on the natural available-column order
        let default_order: Vec<C> = available_columns.keys().copied().collect();
        let target_idx = default_order.iter().position(|c| *c == column).unwrap_or(0);

        self.columns.update(cx, |cols, cx| {
            let mut new_cols = (**cols).clone();

            let mut insert_idx = 0;
            for (idx, key) in new_cols.keys().enumerate() {
                if let Some(pos) = default_order.iter().position(|c| c == key)
                    && pos < target_idx
                {
                    insert_idx = idx + 1;
                }
            }

            new_cols.shift_insert(insert_idx, column, width);
            *cols = Arc::new(new_cols);
            cx.notify();
        });

        self.hidden_column_widths.update(cx, |map, _| {
            map.remove(&column);
        });
    }

    fn build_columns_from_settings(
        settings: Option<&TableSettings>,
    ) -> (IndexMap<C, f32, FxBuildHasher>, FxHashMap<C, f32>) {
        let available_columns = T::available_columns();
        let default_columns = T::default_columns();

        let Some(settings) = settings else {
            return (default_columns, FxHashMap::default());
        };

        let legacy_order: Vec<String>;

        // load column order or derive from hidden_columns (legacy format)
        let column_order: &[String] = if !settings.column_order.is_empty() {
            &settings.column_order
        } else if !settings.hidden_columns.is_empty() {
            legacy_order = default_columns
                .keys()
                .copied()
                .filter(|c| {
                    !settings
                        .hidden_columns
                        .contains(&c.get_column_name().to_string())
                })
                .map(|c| c.ident().to_owned())
                .collect();
            &legacy_order
        } else {
            return (default_columns, FxHashMap::default());
        };

        let mut visible_columns = IndexMap::with_hasher(FxBuildHasher);
        let mut hidden_widths = FxHashMap::default();

        for name in column_order {
            if let Some(col) = C::from_ident(name) {
                let default_width = available_columns.get(&col).copied().unwrap_or(100.0);
                let width = settings
                    .column_widths
                    .get(name.as_str())
                    .copied()
                    .unwrap_or(default_width);
                visible_columns.insert(col, width);
            }
        }

        for (&col, &default_width) in &available_columns {
            if visible_columns.contains_key(&col) {
                continue;
            }
            let width = settings
                .column_widths
                .get(col.ident())
                .copied()
                .unwrap_or(default_width);
            if col.is_hideable() {
                hidden_widths.insert(col, width);
            } else {
                // Non-hideable columns always shown; append after ordered ones.
                visible_columns.insert(col, width);
            }
        }

        (visible_columns, hidden_widths)
    }

    pub fn get_settings(&self, cx: &App) -> TableSettings {
        let columns = self.columns.read(cx);
        let hidden = self.hidden_column_widths.read(cx);

        let mut column_widths = std::collections::HashMap::new();

        for (col, width) in columns.iter() {
            column_widths.insert(col.ident().to_string(), *width);
        }

        for (col, width) in hidden.iter() {
            column_widths.insert(col.ident().to_string(), *width);
        }

        let column_order = columns
            .iter()
            .map(|(col, _)| col.ident().to_owned())
            .collect();

        let sort = self.sort_method.read(cx).map(|sort| TableSortSetting {
            column: sort.column.ident().to_string(),
            direction: sort.direction,
        });

        TableSettings {
            column_widths,
            column_order,
            sort,
            view_mode: match *self.view_mode.read(cx) {
                TableViewMode::List => TableViewModeSetting::List,
                TableViewMode::Grid => TableViewModeSetting::Grid,
            },
            ..Default::default()
        }
    }

    fn reorder_column(&mut self, from: usize, to: usize, cx: &mut App) {
        self.columns.update(cx, |cols, cx| {
            let mut new_cols = (**cols).clone();
            if from == to || from >= new_cols.len() || to >= new_cols.len() {
                return;
            }
            if let Some((key, val)) = new_cols.shift_remove_index(from) {
                new_cols.shift_insert(to, key, val);
            }
            *cols = Arc::new(new_cols);
            cx.notify();
        });
    }

    pub fn get_table_name() -> SharedString {
        T::get_table_name()
    }

    pub fn get_table_key() -> &'static str {
        T::get_table_key()
    }
}

impl<T, C> Table<T, C>
where
    T: TableData<C> + 'static,
    C: Column + 'static,
{
    fn render_header(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let theme = cx.global::<Theme>();
        let sort_method = self.sort_method.read(cx);
        let columns_read = self.columns.read(cx);
        let column_count = columns_read.len();
        let available_columns = T::available_columns();

        let mut header = div()
            .w_full()
            .flex()
            .id("table-header-inner")
            .border_b_1()
            .border_color(theme.border_color);

        if T::has_images() {
            header = header.child(
                div()
                    .w(px(TABLE_IMAGE_COLUMN_WIDTH))
                    .h(px(TABLE_HEADER_HEIGHT))
                    .pl(px(18.0))
                    .pr(px(10.0))
                    .py(px(2.0))
                    .text_sm()
                    .flex_shrink_0()
                    .text_ellipsis(),
            );
        }

        let drop_background_color = theme.background_tertiary;

        for (i, column) in columns_read.iter().enumerate() {
            let is_last = i == column_count - 1;
            let base_width = *column.1;
            let column_id = *column.0;
            let default_width = available_columns
                .get(&column_id)
                .copied()
                .unwrap_or(base_width);

            // if the column is the current sort column, use its sort order for the arrow
            let sort_ascending_if_this_col = if let Some(method) = sort_method.as_ref() {
                if method.column == *column.0 {
                    Some(method.direction == SortDirection::Ascending)
                } else {
                    None
                }
            } else {
                None
            };

            header = header.child(
                div()
                    .overflow_hidden()
                    .flex()
                    .when(!is_last, |this| this.w(px(base_width)))
                    .when(is_last, |this| this.flex_grow(1.0).min_w(px(base_width)))
                    .h(px(TABLE_HEADER_HEIGHT))
                    .pl(px(12.0))
                    .pr(px(8.0))
                    .items_center()
                    .when(T::has_images() && i == 0, |div| div.pl(px(8.0)))
                    .text_sm()
                    .flex_shrink_0()
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(
                        div()
                            .flex_shrink(1.0)
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(column_id.get_column_name()),
                    )
                    .child(
                        icon(match sort_ascending_if_this_col {
                            Some(true) => CHEVRON_UP,
                            Some(false) => CHEVRON_DOWN,
                            None => SELECTOR,
                        })
                        .when(!sort_ascending_if_this_col.is_some(), |this| {
                            this.text_color(theme.text_disabled)
                        })
                        .size(px(14.0))
                        .ml_auto()
                        .flex_shrink_0()
                        .my_auto(),
                    )
                    .id(i)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.sort_method.update(cx, move |this, cx| {
                            if let Some(method) = this.as_mut() {
                                if method.column == column_id {
                                    method.direction = method.direction.reversed();
                                } else {
                                    *this = Some(TableSort {
                                        column: column_id,
                                        direction: SortDirection::Ascending,
                                    });
                                }
                            } else {
                                *this = Some(TableSort {
                                    column: column_id,
                                    direction: SortDirection::Ascending,
                                });
                            }

                            cx.notify();
                        })
                    }))
                    .on_drag(ColumnReorderDrag { source_index: i }, move |_, _, _, cx| {
                        DragPreview::new(cx, column_id.get_column_name())
                    })
                    .drag_over::<ColumnReorderDrag>(move |style, _, _, _| {
                        style.bg(drop_background_color)
                    })
                    .on_drop(cx.listener(move |this, drag: &ColumnReorderDrag, _, cx| {
                        this.reorder_column(drag.source_index, i, cx);
                    })),
            );

            if column_id.is_resizable() && !is_last {
                header = header.child(column_resize_handle(i, self.columns.clone(), default_width));
            }
        }

        let mut column_menu = menu();
        for col in available_columns.keys() {
            let is_visible = columns_read.contains_key(col);
            let is_hideable = col.is_hideable();
            let column_copy = *col;

            column_menu = column_menu.item(
                menu_check_item(
                    col.get_column_name(),
                    is_visible,
                    col.get_column_name(),
                    cx.listener(move |this, _, _, cx| {
                        this.toggle_column(column_copy, cx);
                    }),
                )
                .disabled(!is_hideable),
            );
        }

        context("table-header-context")
            .w_full()
            .with(header)
            .child(div().bg(theme.elevated_background).child(column_menu))
            .into_any_element()
    }

    fn render_body(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let items = self.items.read(cx).ready().cloned();
        let views_model = self.views.clone();
        let rendered_keys = self.rendered_keys.clone();
        let previous_list_start = self.previous_list_start.clone();
        let grid_views_model = self.grid_views.clone();
        let grid_views_to_prune = self.grid_views.clone();
        let view_mode = *self.view_mode.read(cx);
        let grid_scroll_handle = self.grid_scroll_handle.clone();
        let grid_min_item_width = {
            let settings = cx.global::<SettingsGlobal>().model.read(cx);
            clamp_grid_min_item_width(settings.interface.grid_min_item_width)
        };
        let columns = self.columns.clone();
        let list_context_menu_context = self.context_menu_context.clone();
        let grid_context_menu_context = self.context_menu_context.clone();
        let list_handler = self.on_select.clone();
        let grid_handler = self.on_select.clone();
        let list_selection = self.row_selection.clone();
        let grid_selection = self.row_selection.clone();
        let list_vertical_scroll_handle = self.list_vertical_scroll_handle.clone();

        let list_canvas = div()
            .relative()
            .w_full()
            .h_full()
            .flex()
            .flex_col()
            .when_some(items.clone(), |this, items| {
                let items_len = items.len();
                this.child(
                    div()
                        .relative()
                        .w_full()
                        .h_full()
                        .flex_grow(1.0)
                        .min_h(px(0.0))
                        .child({
                            let mut list =
                                uniform_list("table-list", items_len, move |range, _, cx| {
                                    let start = range.start;
                                    let end = range.end;
                                    // uniform_list renders a single row to measure it, which must
                                    // not pull prefetch rows into the cache.
                                    let is_measurement = start == 0 && end == 1;
                                    let materialized_range = if is_measurement {
                                        range
                                    } else {
                                        let movement =
                                            previous_list_start.update(cx, |previous, _| {
                                                let movement = previous.map_or(0, |previous| {
                                                    range.start.abs_diff(previous)
                                                });
                                                *previous = Some(range.start);
                                                movement
                                            });
                                        list_prefetch_range(
                                            range,
                                            items_len,
                                            prefetch_margin(end - start, movement),
                                        )
                                    };
                                    let get_view = |idx: usize, cx: &mut App| {
                                        create_or_retrieve_view(
                                            &views_model,
                                            idx,
                                            |cx| {
                                                TableItem::new(
                                                    cx,
                                                    items[idx].clone(),
                                                    idx,
                                                    &columns,
                                                    list_handler.clone(),
                                                    Some(list_selection.clone()),
                                                    list_context_menu_context.clone(),
                                                )
                                            },
                                            cx,
                                        )
                                    };

                                    // every row in the window stays cached, everything else is
                                    // released once the render pass finishes
                                    let requested: Vec<usize> =
                                        materialized_range.clone().collect();
                                    prune_views_keyed(&views_model, &rendered_keys, &requested, cx);
                                    for idx in materialized_range {
                                        let _ = get_view(idx, cx);
                                    }

                                    (start..end)
                                        .map(|idx| get_view(idx, cx).into_any_element())
                                        .collect()
                                })
                                .track_scroll(&list_vertical_scroll_handle)
                                .w_full()
                                .h_full();
                            // GPUI otherwise maps a horizontal gesture onto this list's only
                            // scrollable axis (Y). Keep X scrolling on the outer viewport.
                            list.style().restrict_scroll_to_axis = Some(true);
                            list
                        }),
                )
            });

        let grid_canvas = {
            let gap = 0.0;
            let grid_padding = 4.0;

            div()
                .relative()
                .w_full()
                .flex()
                .h_full()
                .px(px(grid_padding))
                .overflow_y_hidden()
                .when_some(items.clone(), |this, items| {
                    let items_len = items.len();
                    this.child(
                        uniform_grid(
                            "grid-list",
                            items_len,
                            grid_scroll_handle.clone(),
                            move |idx, item_width, _, cx| {
                                let item_id = items[idx].clone();

                                let view = create_or_retrieve_view(
                                    &grid_views_model,
                                    idx,
                                    |cx| {
                                        grid_item::GridItem::new(
                                            cx,
                                            item_id,
                                            idx,
                                            grid_handler.clone(),
                                            Some(grid_selection.clone()),
                                            grid_context_menu_context.clone(),
                                            GridContext::Table,
                                        )
                                    },
                                    cx,
                                );

                                view.update(cx, |item, cx| {
                                    item.set_image_target(item_width, cx);
                                });

                                div().size_full().child(view).into_any_element()
                            },
                        )
                        .min_item_width(px(grid_min_item_width))
                        .gap(px(gap))
                        .on_visible_range(move |range, _, cx| {
                            grid_views_to_prune.update(cx, |views, _| {
                                views.retain(|idx, _| range.contains(idx));
                            });
                        })
                        .py(px(grid_padding)),
                    )
                    .child(floating_scrollbar("grid-scrollbar", grid_scroll_handle).right(px(4.0)))
                })
        };

        match view_mode {
            TableViewMode::List => list_canvas.into_any_element(),
            TableViewMode::Grid => grid_canvas.into_any_element(),
        }
    }
}

impl<T, C> Render for Table<T, C>
where
    T: TableData<C> + 'static,
    C: Column + 'static,
{
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let view_mode = *self.view_mode.read(cx);
        let list_vertical_scroll_handle = self.list_vertical_scroll_handle.clone();
        let list_horizontal_scroll_handle = self.list_horizontal_scroll_handle.clone();
        let sidebar = self
            .filter_sidebar
            .clone()
            .filter(|_| self.is_filter_sidebar_open(cx));
        // In list view the sidebar floats over the table, so the table's scrollable width grows
        // by the sidebar's to let every column be scrolled out from underneath it.
        let sidebar_overlap = if sidebar.is_some() && view_mode == TableViewMode::List {
            FILTER_SIDEBAR_WIDTH + FILTER_SIDEBAR_MARGIN * 2.0
        } else {
            0.0
        };
        let table_min_width = self.columns.read(cx).values().sum::<f32>()
            + if T::has_images() {
                TABLE_IMAGE_COLUMN_WIDTH
            } else {
                0.0
            }
            + sidebar_overlap;
        // filters that match nothing would otherwise leave a blank table
        let filtered_to_nothing = !self.applied_filter.is_empty()
            && self
                .items
                .read(cx)
                .ready()
                .is_some_and(|items| items.is_empty());
        let empty_state = filtered_to_nothing.then(|| {
            let theme = cx.global::<Theme>();
            let sidebar_width = if self.is_filter_sidebar_open(cx) {
                FILTER_SIDEBAR_WIDTH + FILTER_SIDEBAR_MARGIN * 2.0
            } else {
                0.0
            };
            div()
                .absolute()
                .left_0()
                .right(px(sidebar_width))
                .top(px(if view_mode == TableViewMode::List {
                    TABLE_HEADER_HEIGHT
                } else {
                    0.0
                }))
                .bottom_0()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(10.0))
                .p(px(16.0))
                .text_sm()
                .text_color(theme.text_secondary)
                .child(tr!(
                    "FILTER_NO_MATCHES",
                    "Nothing matches the current filters."
                ))
                .child(
                    button()
                        .id("table-clear-filters")
                        .child(tr!("FILTER_CLEAR_FILTERS", "Clear filters"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(state) = &this.filter_state {
                                state.update(cx, |state, cx| {
                                    state.clear();
                                    cx.notify();
                                });
                            }
                        })),
                )
        });
        let body = AnyView::from(self.body.clone()).cached(
            StyleRefinement::default()
                .w_full()
                .h_full()
                .flex_grow(1.0)
                .min_h(px(0.0)),
        );

        div()
            .id(T::get_table_name())
            .clear_selection_on_click_outside(&self.selection)
            .overflow_hidden()
            .flex()
            .flex_col()
            .w_full()
            .h_full()
            .child(match view_mode {
                TableViewMode::List => {
                    let mut horizontal_viewport = div()
                        .id(format!("{}-horizontal-scroll", T::get_table_name()))
                        .overflow_x_scroll()
                        .overflow_y_hidden()
                        .track_scroll(&list_horizontal_scroll_handle)
                        .flex()
                        .flex_col()
                        .flex_grow(1.0)
                        .min_h(px(0.0));

                    // GPUI otherwise maps a vertical wheel delta onto this viewport's only
                    // scrollable axis (X). Keep Y scrolling on the inner uniform list.
                    horizontal_viewport.style().restrict_scroll_to_axis = Some(true);

                    horizontal_viewport
                        .child(
                            div()
                                .relative()
                                .min_w(px(table_min_width))
                                .size_full()
                                .flex()
                                .flex_col()
                                .child(
                                    AnyView::from(self.header.clone()).cached(
                                        StyleRefinement::default()
                                            .w_full()
                                            // header cells plus the bottom border
                                            .h(px(TABLE_HEADER_HEIGHT + 1.0))
                                            .flex_shrink_0(),
                                    ),
                                )
                                .child(body),
                        )
                        .into_any_element()
                }
                TableViewMode::Grid => div()
                    .flex()
                    .size_full()
                    .child(div().flex_1().min_w(px(0.0)).h_full().child(body))
                    .when_some(sidebar.clone(), |this, sidebar| {
                        this.child(
                            div()
                                .h_full()
                                .flex()
                                .flex_shrink_0()
                                .py(px(FILTER_SIDEBAR_MARGIN))
                                .pr(px(FILTER_SIDEBAR_MARGIN))
                                .child(sidebar),
                        )
                    })
                    .into_any_element(),
            })
            .when(view_mode == TableViewMode::List, |this| {
                this.child(
                    floating_scrollbar("list-vertical-scrollbar", list_vertical_scroll_handle)
                        .top(px(TABLE_HEADER_HEIGHT))
                        .right(px(4.0 + sidebar_overlap))
                        .bottom(px(14.0))
                        .on_interaction({
                            let body = self.body.downgrade();
                            move |_, cx| {
                                let _ = body.update(cx, |_, cx| cx.notify());
                            }
                        }),
                )
                .child(
                    floating_scrollbar("list-horizontal-scrollbar", list_horizontal_scroll_handle)
                        .axis(ScrollbarAxis::Horizontal)
                        .left(px(4.0))
                        .right(px(14.0 + sidebar_overlap)),
                )
                .when_some(sidebar, |this, sidebar| {
                    this.child(
                        div()
                            .absolute()
                            .top(px(FILTER_SIDEBAR_MARGIN))
                            .right(px(FILTER_SIDEBAR_MARGIN))
                            .bottom(px(FILTER_SIDEBAR_MARGIN))
                            .flex()
                            .flex_col()
                            .child(sidebar),
                    )
                })
            })
            .children(empty_state)
    }
}

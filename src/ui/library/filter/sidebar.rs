use cntp_i18n::tr;
use gpui::{prelude::FluentBuilder, *};
use rustc_hash::FxHashMap;

use crate::{
    library::db::RangeFilter,
    ui::{
        components::{
            checkbox::Checkbox,
            icons::{CHECK, CROSS, DOTS_VERTICAL, PLUS, REFRESH},
            labeled_slider::labeled_slider,
            menu::{menu, menu_item, menu_separator},
            nav_button::nav_button,
            popover::{PopoverPosition, popover},
            scrollbar::floating_scrollbar,
            tooltip::build_tooltip,
        },
        constants::PANEL_ROUNDING,
        library::collections::collections,
        theme::Theme,
    },
};

use super::{
    FilterField, FilterState,
    catalog::{CatalogData, FilterCatalog},
    filter_catalog, format_length,
    save::{
        SaveCollectionDialog, can_save_as_collection, discard_changes, has_unsaved_changes,
        save_changes,
    },
    tag_input::TagInput,
};

pub const FILTER_SIDEBAR_WIDTH: f32 = 280.0;
/// Space between the floating sidebar and the edges of the table.
pub const FILTER_SIDEBAR_MARGIN: f32 = 6.0;
const PADDING: f32 = 12.0;

/// The panel of filters for one table.
pub struct FilterSidebar {
    state: Entity<FilterState>,
    catalog: Entity<FilterCatalog>,
    tag_inputs: FxHashMap<FilterField, Entity<TagInput>>,
    scroll_handle: ScrollHandle,
    menu_open: bool,
    save_dialog: Entity<SaveCollectionDialog>,
}

impl FilterSidebar {
    pub fn new(cx: &mut App, state: Entity<FilterState>) -> Entity<Self> {
        cx.new(|cx| {
            let catalog = filter_catalog(cx);
            let popup_width = px(FILTER_SIDEBAR_WIDTH - PADDING * 2.0);

            let tag_inputs = state
                .read(cx)
                .fields
                .iter()
                .filter_map(|field| {
                    let placeholder = tag_placeholder(*field)?;
                    let input = TagInput::new(
                        cx,
                        state.clone(),
                        catalog.clone(),
                        *field,
                        placeholder,
                        popup_width,
                    );
                    Some((*field, input))
                })
                .collect();

            cx.observe(&state, |this: &mut Self, state, cx| {
                if state.read(cx).open {
                    this.catalog
                        .update(cx, |catalog, cx| catalog.ensure_loaded(cx));
                }
                cx.notify();
            })
            .detach();
            cx.observe(&catalog, |_, _, cx| cx.notify()).detach();

            if state.read(cx).open {
                catalog.update(cx, |catalog, cx| catalog.ensure_loaded(cx));
            }

            if state.read(cx).collection.is_some() {
                // whether there are unsaved changes depends on the saved filter
                let collections = collections(cx);
                cx.observe(&collections, |_, _, cx| cx.notify()).detach();
            }

            let save_dialog = SaveCollectionDialog::new(cx, state.clone());

            Self {
                state,
                catalog,
                tag_inputs,
                scroll_handle: ScrollHandle::new(),
                menu_open: false,
                save_dialog,
            }
        })
    }

    fn set_menu_open(&mut self, open: bool, cx: &mut Context<Self>) {
        if self.menu_open != open {
            self.menu_open = open;
            cx.notify();
        }
    }

    fn render_menu(
        &self,
        active_count: usize,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = self.state.read(cx);
        let collection_id = state.collection;
        let can_save_as = can_save_as_collection(state);
        let has_unsaved_changes = has_unsaved_changes(&self.state, cx);
        let weak = cx.entity().downgrade();

        let menu = menu()
            .item(
                menu_item(
                    "filter-save-as-collection",
                    Some(PLUS),
                    tr!("FILTER_SAVE_AS_COLLECTION", "Save as collection"),
                    {
                        let weak = weak.clone();
                        move |_, window, cx| {
                            weak.update(cx, |this, cx| {
                                this.set_menu_open(false, cx);
                                this.save_dialog
                                    .update(cx, |dialog, cx| dialog.show(window, cx));
                            })
                            .ok();
                        }
                    },
                )
                .disabled(!can_save_as),
            )
            .when_some(collection_id, |menu, _| {
                let weak = weak.clone();
                let state = self.state.clone();
                menu.item(
                    menu_item(
                        "filter-save-collection",
                        Some(CHECK),
                        tr!("FILTER_SAVE_COLLECTION", "Save changes to collection"),
                        move |_, _, cx| {
                            save_changes(&state, cx);
                            weak.update(cx, |this, cx| this.set_menu_open(false, cx))
                                .ok();
                        },
                    )
                    .disabled(!has_unsaved_changes),
                )
            })
            .item(menu_separator())
            .item(if collection_id.is_some() {
                // in a collection, clearing goes back to the saved filters rather than to none
                let weak = weak.clone();
                menu_item(
                    "filter-clear-unsaved",
                    Some(REFRESH),
                    tr!("FILTER_CLEAR_UNSAVED", "Clear unsaved"),
                    move |_, _, cx| {
                        weak.update(cx, |this, cx| {
                            discard_changes(&this.state, cx);
                            this.set_menu_open(false, cx);
                        })
                        .ok();
                    },
                )
                .disabled(!has_unsaved_changes)
            } else {
                let weak = weak.clone();
                menu_item(
                    "filter-clear-all",
                    Some(CROSS),
                    tr!("FILTER_CLEAR_ALL", "Clear all"),
                    move |_, _, cx| {
                        weak.update(cx, |this, cx| {
                            this.state.update(cx, |state, cx| {
                                state.clear();
                                cx.notify();
                            });
                            this.set_menu_open(false, cx);
                        })
                        .ok();
                    },
                )
                .disabled(active_count == 0)
            });

        let menu_open = self.menu_open;
        div()
            .relative()
            .ml_auto()
            .child(
                nav_button("filter-menu", DOTS_VERTICAL)
                    .when(menu_open, |this| {
                        this.bg(theme.nav_button_pressed)
                            .border_color(theme.nav_button_pressed_border)
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            this.set_menu_open(!menu_open, cx);
                        }),
                    )
                    .tooltip(build_tooltip(tr!("FILTER_MENU", "More options"))),
            )
            .when(menu_open, |this| {
                let weak_dismiss = weak.clone();
                let weak_out = weak.clone();
                this.child(
                    popover()
                        .position(PopoverPosition::BottomRight)
                        .edge_offset(px(4.0))
                        .p(px(0.0))
                        .on_dismiss(move |_, cx| {
                            weak_dismiss
                                .update(cx, |this, cx| this.set_menu_open(false, cx))
                                .ok();
                        })
                        .on_mouse_down_out(move |_, _, cx| {
                            weak_out
                                .update(cx, |this, cx| this.set_menu_open(false, cx))
                                .ok();
                        })
                        .child(div().min_w(px(220.0)).child(menu)),
                )
            })
            .into_any_element()
    }

    fn reset_field(&self, field: FilterField, cx: &mut App) {
        self.state.update(cx, |state, cx| {
            if let Some(group) = state.group_mut(field) {
                group.chips.clear();
            }
            if let Some(range) = state.range_mut(field) {
                *range = RangeFilter::default();
            }
            if field == FilterField::Liked {
                state.liked_only = false;
            }
            cx.notify();
        });
    }

    fn render_range(
        &self,
        field: FilterField,
        range: RangeFilter,
        data: Option<&CatalogData>,
        theme: &Theme,
    ) -> AnyElement {
        let Some((low, high)) = data.and_then(|data| range_bounds(field, data)) else {
            return div()
                .text_xs()
                .text_color(theme.text_secondary)
                .child(tr!("FILTER_NO_RANGE", "Not enough data to filter by this."))
                .into_any_element();
        };

        let selected_low = range.min.unwrap_or(low).clamp(low, high);
        let selected_high = range.max.unwrap_or(high).clamp(low, high);
        let state = self.state.clone();

        let format: fn(f32) -> SharedString = match field {
            FilterField::TrackLength | FilterField::AlbumLength => format_length,
            _ => |value| format!("{value:.0}").into(),
        };

        labeled_slider(("filter-range", field_index(field)))
            .slider_id(("filter-range-track", field_index(field)))
            .w_full()
            .min(low as f32)
            .max(high as f32)
            .step(1.0)
            .range(selected_low as f32, selected_high as f32)
            .format_value(format)
            .on_range_change(move |a, b, _, cx| {
                let next = RangeFilter {
                    min: Some(a.round() as i64).filter(|min| *min > low),
                    max: Some(b.round() as i64).filter(|max| *max < high),
                };
                state.update(cx, |state, cx| {
                    if let Some(range) = state.range_mut(field)
                        && *range != next
                    {
                        *range = next;
                        cx.notify();
                    }
                });
            })
            .into_any_element()
    }

    fn render_liked(&self, checked: bool, theme: &Theme) -> AnyElement {
        let state = self.state.clone();
        div()
            .id("filter-liked")
            .flex()
            .items_center()
            .gap(px(8.0))
            .text_sm()
            .text_color(theme.text)
            .cursor_pointer()
            .child(Checkbox::new("filter-liked-checkbox", checked))
            .child(tr!("FILTER_LIKED_ONLY", "Only show liked songs"))
            .on_click(move |_, _, cx| {
                state.update(cx, |state, cx| {
                    state.liked_only = !state.liked_only;
                    cx.notify();
                });
            })
            .into_any_element()
    }
}

impl Render for FilterSidebar {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.global::<Theme>().clone();
        let state = self.state.read(cx);
        let fields = state.fields;
        let active_count = state.active_count();
        let data = self.catalog.read(cx).data().cloned();

        let sections = fields
            .iter()
            .map(|field| {
                let field = *field;
                let state = self.state.read(cx);
                let active = state.is_field_active(field);
                let (gap, control) = if let Some(input) = self.tag_inputs.get(&field) {
                    (px(6.0), input.clone().into_any_element())
                } else if let Some(range) = state.range(field) {
                    (
                        px(3.0),
                        self.render_range(field, range, data.as_deref(), &theme),
                    )
                } else {
                    (px(3.0), self.render_liked(state.liked_only, &theme))
                };

                div()
                    .flex()
                    .flex_col()
                    .gap(gap)
                    .when_some(field_title(field), |this, title| {
                        this.child(
                            div()
                                .flex()
                                .items_center()
                                .h(px(16.0))
                                .text_xs()
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(theme.text_secondary)
                                .child(title)
                                .when(active, |this| {
                                    this.child(
                                        div()
                                            .id(("filter-reset", field_index(field)))
                                            .ml_auto()
                                            .px(px(4.0))
                                            .rounded(px(3.0))
                                            .font_weight(FontWeight::NORMAL)
                                            .cursor_pointer()
                                            .hover(|this| {
                                                this.text_color(theme.text)
                                                    .bg(theme.nav_button_hover)
                                            })
                                            .child(tr!("FILTER_RESET", "Reset"))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.reset_field(field, cx)
                                            })),
                                    )
                                }),
                        )
                    })
                    .child(control)
            })
            .collect::<Vec<_>>();

        let menu = self.render_menu(active_count, &theme, cx);

        let header = div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap(px(6.0))
            .h(px(41.0))
            .pl(px(PADDING))
            .pr(px(6.0))
            .border_b_1()
            .border_color(theme.elevated_border_color)
            .child(
                div()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_sm()
                    .child(tr!("FILTERS", "Filters")),
            )
            .when(active_count > 0, |this| {
                this.child(
                    div()
                        .px(px(6.0))
                        .rounded_full()
                        .bg(theme.button_primary)
                        .text_color(theme.button_primary_text)
                        .text_xs()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(active_count.to_string()),
                )
            })
            .child(menu)
            .child(
                nav_button("filter-sidebar-close", CROSS)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.update(cx, |state, cx| {
                            state.open = false;
                            cx.notify();
                        });
                    }))
                    .tooltip(build_tooltip(tr!("FILTER_CLOSE", "Hide filters"))),
            );

        div()
            .id("filter-sidebar")
            .occlude()
            .w(px(FILTER_SIDEBAR_WIDTH))
            // sized by the wrapper: stretched to full height next to the grid, fit to the
            // content (capped at the available height) when floating over the list
            .max_h_full()
            .flex()
            .flex_col()
            .flex_shrink_0()
            .overflow_hidden()
            .rounded(PANEL_ROUNDING)
            .bg(theme.elevated_background)
            .border_1()
            .border_color(theme.elevated_border_color)
            .shadow_lg()
            .child(self.save_dialog.clone())
            .child(header)
            .child(
                div()
                    .relative()
                    .flex()
                    .flex_col()
                    .flex_auto()
                    .min_h(px(0.0))
                    .child(
                        div()
                            .id("filter-sidebar-scroll")
                            .flex_auto()
                            .min_h(px(0.0))
                            .overflow_y_scroll()
                            .track_scroll(&self.scroll_handle)
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(12.0))
                                    .px(px(PADDING))
                                    .pt(px(PADDING))
                                    .pb(px(PADDING + 4.0))
                                    .children(sections),
                            ),
                    )
                    .child(
                        floating_scrollbar("filter-sidebar-scrollbar", self.scroll_handle.clone())
                            .right(px(2.0)),
                    ),
            )
    }
}

fn tag_placeholder(field: FilterField) -> Option<SharedString> {
    Some(match field {
        FilterField::Text => tr!("FILTER_TEXT_PLACEHOLDER", "Type and press Enter…").into(),
        FilterField::Artists => tr!("FILTER_ARTISTS_PLACEHOLDER", "Add artists…").into(),
        FilterField::Albums => tr!("FILTER_ALBUMS_PLACEHOLDER", "Add albums…").into(),
        FilterField::Genres => tr!("FILTER_GENRES_PLACEHOLDER", "Add genres…").into(),
        _ => return None,
    })
}

fn field_title(field: FilterField) -> Option<SharedString> {
    Some(match field {
        FilterField::Text => tr!("FILTER_TEXT", "Contains text").into(),
        FilterField::Artists => tr!("FILTER_ARTISTS", "Artists").into(),
        FilterField::Albums => tr!("FILTER_ALBUMS", "Albums").into(),
        FilterField::Genres => tr!("FILTER_GENRES", "Genres").into(),
        FilterField::Year => tr!("FILTER_YEAR", "Release year").into(),
        FilterField::TrackLength | FilterField::AlbumLength => {
            tr!("FILTER_LENGTH", "Length").into()
        }
        FilterField::AlbumTrackCount | FilterField::ArtistTrackCount => {
            tr!("FILTER_TRACK_COUNT", "Number of tracks").into()
        }
        FilterField::ArtistAlbumCount => tr!("FILTER_ALBUM_COUNT", "Number of albums").into(),
        FilterField::Liked => return None,
    })
}

/// A stable index for element ids.
fn field_index(field: FilterField) -> usize {
    field as usize
}

/// The selectable range of a range field, or `None` when the library has nothing to range over.
fn range_bounds(field: FilterField, data: &CatalogData) -> Option<(i64, i64)> {
    let bounds = &data.bounds;
    let (low, high) = match field {
        FilterField::Year => (bounds.min_year?, bounds.max_year?),
        FilterField::TrackLength => (0, bounds.max_track_duration?),
        FilterField::AlbumLength => (0, bounds.max_album_length?),
        FilterField::AlbumTrackCount => (1, bounds.max_album_tracks?),
        FilterField::ArtistTrackCount => (0, bounds.max_artist_tracks?),
        FilterField::ArtistAlbumCount => (0, bounds.max_artist_albums?),
        _ => return None,
    };
    (high > low).then_some((low, high))
}

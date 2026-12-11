use cntp_i18n::tr;
use gpui::{prelude::FluentBuilder, *};

use crate::{
    library::db::{MatchMode, has_wildcard},
    ui::{
        components::{
            icons::{CHEVRON_DOWN, CROSS, icon},
            input::{Backspace, EnrichedInputAction, TextInput},
            menu::{menu, menu_check_item},
        },
        constants::{INNER_CONTROL_ROUNDING, MAIN_CONTROL_ROUNDING},
        models::LIKED_SONGS_PLAYLIST_ID,
        theme::Theme,
    },
};

use super::{
    FilterChip, FilterField, FilterState,
    catalog::{CatalogEntry, FilterCatalog},
};

actions!(filter, [Dismiss]);

const MAX_SUGGESTIONS: usize = 8;

#[derive(Clone)]
enum Suggestion {
    Pattern {
        pattern: SharedString,
        matches: usize,
    },
    Entry(CatalogEntry),
}

/// The input for one of the sidebar's tag filters, holding its chips, suggestions and any/all
/// selector in a single box.
pub struct TagInput {
    state: Entity<FilterState>,
    catalog: Entity<FilterCatalog>,
    field: FilterField,
    input: Entity<TextInput>,
    focus: FocusHandle,
    query: SharedString,
    suggestions: Vec<Suggestion>,
    highlighted: usize,
    suggestions_open: bool,
    mode_menu_open: bool,
    popup_width: Pixels,
    focus_subscriptions: Option<[Subscription; 2]>,
}

impl TagInput {
    pub fn new(
        cx: &mut App,
        state: Entity<FilterState>,
        catalog: Entity<FilterCatalog>,
        field: FilterField,
        placeholder: SharedString,
        popup_width: Pixels,
    ) -> Entity<Self> {
        cx.new(|cx| {
            let focus = cx.focus_handle();
            let this: WeakEntity<Self> = cx.weak_entity();
            let handler = Box::new(
                move |action: EnrichedInputAction, _: &mut Window, cx: &mut App| {
                    // the input is still being updated while it calls this handler
                    let this = this.clone();
                    cx.defer(move |cx| {
                        this.update(cx, |this, cx| this.handle_input_action(action, cx))
                            .ok();
                    });
                },
            );
            let input = TextInput::new(cx, focus.clone(), None, Some(placeholder), Some(handler));

            cx.subscribe(&input, |this: &mut Self, _, query: &String, cx| {
                this.query = query.clone().into();
                this.suggestions_open = !query.trim().is_empty();
                this.highlighted = 0;
                this.refresh_suggestions(cx);
            })
            .detach();
            cx.observe(&catalog, |this: &mut Self, _, cx| {
                this.refresh_suggestions(cx)
            })
            .detach();
            cx.observe(&state, |this: &mut Self, _, cx| {
                this.refresh_suggestions(cx)
            })
            .detach();

            let mut this = Self {
                state,
                catalog,
                field,
                input,
                focus,
                query: SharedString::default(),
                suggestions: Vec::new(),
                highlighted: 0,
                suggestions_open: false,
                mode_menu_open: false,
                popup_width,
                focus_subscriptions: None,
            };
            this.refresh_suggestions(cx);
            this
        })
    }

    fn typed_pattern(&self) -> Option<SharedString> {
        let pattern = self.query.trim();
        has_wildcard(pattern).then(|| pattern.to_owned().into())
    }

    fn refresh_suggestions(&mut self, cx: &mut Context<Self>) {
        self.suggestions = if self.field == FilterField::Text {
            Vec::new()
        } else {
            let selected: Vec<i64> = self
                .state
                .read(cx)
                .group(self.field)
                .map(|group| {
                    group
                        .chips
                        .iter()
                        .filter(|chip| !chip.is_pattern())
                        .map(|chip| chip.id)
                        .collect()
                })
                .unwrap_or_default();
            let catalog = self.catalog.read(cx);
            let data = catalog.data();
            // a pattern is offered first, so Enter adds it rather than one of its matches
            let pattern = self.typed_pattern().map(|pattern| Suggestion::Pattern {
                matches: data.map_or(0, |data| data.count_matching(self.field, &pattern)),
                pattern,
            });
            pattern
                .into_iter()
                .chain(
                    data.map(|data| {
                        data.search(self.field, &self.query, &selected, MAX_SUGGESTIONS)
                    })
                    .unwrap_or_default()
                    .into_iter()
                    .map(Suggestion::Entry),
                )
                .collect()
        };
        self.highlighted = self
            .highlighted
            .min(self.suggestions.len().saturating_sub(1));
        cx.notify();
    }

    fn handle_input_action(&mut self, action: EnrichedInputAction, cx: &mut Context<Self>) {
        let count = self.suggestions.len();
        match action {
            // the first arrow press only opens the list
            EnrichedInputAction::Next | EnrichedInputAction::Previous
                if count > 0 && !self.suggestions_open =>
            {
                self.suggestions_open = true;
                self.highlighted = 0;
                cx.notify();
            }
            EnrichedInputAction::Next if count > 0 => {
                self.highlighted = (self.highlighted + 1) % count;
                cx.notify();
            }
            EnrichedInputAction::Previous if count > 0 => {
                self.highlighted = (self.highlighted + count - 1) % count;
                cx.notify();
            }
            EnrichedInputAction::Accept => {
                if self.field == FilterField::Text {
                    let text = self.query.trim();
                    if !text.is_empty() {
                        self.add_chip(
                            FilterChip {
                                id: 0,
                                label: text.to_owned().into(),
                            },
                            cx,
                        );
                    }
                } else if self.suggestions_open
                    && let Some(suggestion) = self.suggestions.get(self.highlighted).cloned()
                {
                    self.add_suggestion(&suggestion, cx);
                } else if let Some(pattern) = self.typed_pattern() {
                    self.add_chip(FilterChip::pattern(pattern), cx);
                }
            }
            _ => {}
        }
    }

    fn add_suggestion(&mut self, suggestion: &Suggestion, cx: &mut Context<Self>) {
        let chip = match suggestion {
            Suggestion::Pattern { pattern, .. } => FilterChip::pattern(pattern.clone()),
            Suggestion::Entry(entry) => FilterChip {
                id: entry.id,
                label: entry.name.clone(),
            },
        };
        self.add_chip(chip, cx);
    }

    fn add_chip(&mut self, chip: FilterChip, cx: &mut Context<Self>) {
        let field = self.field;
        self.state.update(cx, |state, cx| {
            if let Some(group) = state.group_mut(field)
                && group.add(chip)
            {
                cx.notify();
            }
        });
        // stay open only when the user was browsing the list rather than typing
        self.suggestions_open &= self.query.is_empty();
        self.input.update(cx, |input, cx| {
            input.reset();
            cx.notify();
        });
        self.query = SharedString::default();
        self.highlighted = 0;
        self.refresh_suggestions(cx);
    }

    fn remove_chip(&mut self, index: usize, cx: &mut Context<Self>) {
        let field = self.field;
        self.state.update(cx, |state, cx| {
            if let Some(group) = state.group_mut(field)
                && index < group.chips.len()
            {
                group.chips.remove(index);
                cx.notify();
            }
        });
    }

    fn set_mode(&mut self, mode: MatchMode, cx: &mut Context<Self>) {
        let field = self.field;
        self.mode_menu_open = false;
        self.state.update(cx, |state, cx| {
            if let Some(group) = state.group_mut(field)
                && group.mode != mode
            {
                group.mode = mode;
                cx.notify();
            }
        });
        cx.notify();
    }

    fn render_chip(
        &self,
        index: usize,
        chip: &FilterChip,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let label: SharedString = if self.field == FilterField::Text {
            format!("“{}”", chip.label).into()
        } else if self.field == FilterField::Playlists && chip.id == LIKED_SONGS_PLAYLIST_ID {
            // saved collections hold the untranslated name
            tr!("LIKED_SONGS").into()
        } else {
            chip.label.clone()
        };
        let is_pattern = self.field != FilterField::Text && chip.is_pattern();

        div()
            .flex()
            .items_center()
            .flex_shrink_0()
            .max_w_full()
            .h(px(22.0))
            .pl(px(7.0))
            .pr(px(2.0))
            .gap(px(2.0))
            .rounded(INNER_CONTROL_ROUNDING)
            .bg(theme.background_tertiary)
            .border_1()
            .border_color(theme.inner_border_color)
            .text_xs()
            .when(is_pattern, |this| this.border_dashed())
            .child(
                div()
                    .min_w(px(0.0))
                    .max_w(px(170.0))
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .child(label),
            )
            .child(
                div()
                    .id(("filter-chip-remove", index))
                    .flex_shrink_0()
                    .size(px(16.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(3.0))
                    .text_color(theme.text_secondary)
                    .cursor_pointer()
                    .hover(|this| this.bg(theme.nav_button_hover).text_color(theme.text))
                    .child(icon(CROSS).size(px(12.0)))
                    .on_click(cx.listener(move |this, _, _, cx| this.remove_chip(index, cx))),
            )
    }

    fn render_mode_selector(
        &self,
        mode: MatchMode,
        chip_count: usize,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let label = match mode {
            MatchMode::Any => tr!("FILTER_MODE_OR_SHORT", "OR"),
            MatchMode::All => tr!("FILTER_MODE_AND_SHORT", "AND"),
        };

        let popup = self.mode_menu_open.then(|| {
            let option = |id: &'static str, option: MatchMode, text: SharedString| {
                menu_check_item(
                    id,
                    mode == option,
                    text,
                    cx.listener(move |this, _, _, cx| this.set_mode(option, cx)),
                )
            };
            // hangs from the selector's bottom-right corner
            div().absolute().top(relative(1.0)).right_0().child(
                anchored().anchor(Anchor::TopRight).child(deferred(
                    div()
                        .occlude()
                        .mt(px(4.0))
                        .w(px(190.0))
                        .bg(theme.elevated_background)
                        .border_1()
                        .border_color(theme.elevated_border_color)
                        .rounded(px(6.0))
                        .shadow_md()
                        .on_mouse_down_out(cx.listener(|this, _, _, cx| {
                            this.mode_menu_open = false;
                            cx.notify();
                        }))
                        .child(
                            menu()
                                .full_width()
                                .item(option(
                                    "filter-mode-any",
                                    MatchMode::Any,
                                    tr!("FILTER_MODE_ANY", "Match any (OR)").into(),
                                ))
                                .item(option(
                                    "filter-mode-all",
                                    MatchMode::All,
                                    tr!("FILTER_MODE_ALL", "Match all (AND)").into(),
                                )),
                        ),
                )),
            )
        });

        div()
            .relative()
            .flex_shrink_0()
            .flex()
            .flex_col()
            .items_end()
            .child(
                div()
                    .id("filter-mode")
                    .flex()
                    .items_center()
                    .gap(px(1.0))
                    .h(px(22.0))
                    .pl(px(6.0))
                    .pr(px(3.0))
                    .rounded(INNER_CONTROL_ROUNDING)
                    .text_xs()
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(if chip_count > 1 {
                        theme.text
                    } else {
                        theme.text_secondary
                    })
                    .cursor_pointer()
                    .hover(|this| this.bg(theme.nav_button_hover))
                    .active(|this| this.bg(theme.nav_button_active))
                    .child(label)
                    .child(icon(CHEVRON_DOWN).size(px(12.0)))
                    .on_mouse_down(MouseButton::Left, {
                        // the menu's mouse-down-out handler has already closed it by the time
                        // this runs, so toggle from the state the menu was rendered with
                        let was_open = self.mode_menu_open;
                        cx.listener(move |this, _, window, cx| {
                            // keeps the click from refocusing the text field underneath
                            window.prevent_default();
                            cx.stop_propagation();
                            this.mode_menu_open = !was_open;
                            cx.notify();
                        })
                    }),
            )
            .children(popup)
    }

    fn render_suggestions(
        &self,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let rows = self
            .suggestions
            .iter()
            .enumerate()
            .map(|(index, suggestion)| {
                let highlighted = index == self.highlighted;
                let suggestion = suggestion.clone();
                let (name, detail): (SharedString, Option<SharedString>) = match &suggestion {
                    Suggestion::Pattern { pattern, matches } => (
                        tr!(
                            "FILTER_PATTERN_SUGGESTION",
                            "Anything matching “{{pattern}}”",
                            pattern = pattern.to_string()
                        )
                        .into(),
                        Some(
                            cntp_i18n::trn!(
                                "FILTER_PATTERN_MATCHES",
                                "{{count}} match",
                                "{{count}} matches",
                                count = *matches
                            )
                            .into(),
                        ),
                    ),
                    Suggestion::Entry(entry) => (entry.name.clone(), entry.detail.clone()),
                };
                div()
                    .id(("filter-suggestion", index))
                    .flex()
                    .flex_col()
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded(INNER_CONTROL_ROUNDING)
                    .border_1()
                    .border_color(gpui::transparent_black())
                    .cursor_pointer()
                    .when(highlighted, |this| {
                        this.bg(theme.menu_item_hover)
                            .border_color(theme.menu_item_border_hover)
                    })
                    .hover(|this| {
                        this.bg(theme.menu_item_hover)
                            .border_color(theme.menu_item_border_hover)
                    })
                    .child(
                        div()
                            .text_sm()
                            .overflow_hidden()
                            .text_ellipsis()
                            .whitespace_nowrap()
                            .child(name),
                    )
                    .when_some(detail, |this, detail| {
                        this.child(
                            div()
                                .text_xs()
                                .text_color(theme.text_secondary)
                                .overflow_hidden()
                                .text_ellipsis()
                                .whitespace_nowrap()
                                .child(detail),
                        )
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            // keeps focus in the text field so several values can be picked
                            window.prevent_default();
                            cx.stop_propagation();
                            this.add_suggestion(&suggestion, cx);
                        }),
                    )
            })
            .collect::<Vec<_>>();

        anchored().anchor(Anchor::TopLeft).child(deferred(
            div()
                .id("filter-suggestions")
                .occlude()
                .mt(px(4.0))
                .w(self.popup_width)
                .max_h(px(280.0))
                .overflow_y_scroll()
                .p(px(3.0))
                .bg(theme.elevated_background)
                .border_1()
                .border_color(theme.elevated_border_color)
                .rounded(px(6.0))
                .shadow_md()
                .children(rows),
        ))
    }
}

impl Render for TagInput {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.focus_subscriptions.is_none() {
            let focus = self.focus.clone();
            self.focus_subscriptions = Some([
                cx.on_focus(&focus, window, |_, _, cx| cx.notify()),
                cx.on_blur(&focus, window, |this, _, cx| {
                    this.suggestions_open = false;
                    this.mode_menu_open = false;
                    cx.notify();
                }),
            ]);
        }

        let theme = cx.global::<Theme>().clone();
        let focused = self.focus.is_focused(window);
        let (chips, mode) = self
            .state
            .read(cx)
            .group(self.field)
            .map(|group| (group.chips.clone(), group.mode))
            .unwrap_or_default();
        let show_suggestions = focused
            && self.suggestions_open
            && !self.mode_menu_open
            && !self.suggestions.is_empty();
        let has_chips = !chips.is_empty();

        let chip_elements = chips
            .iter()
            .enumerate()
            .map(|(index, chip)| self.render_chip(index, chip, &theme, cx))
            .collect::<Vec<_>>();

        let field_box = div()
            .id("filter-tag-input")
            .key_context("FilterTagInput")
            .flex()
            .items_start()
            .gap(px(4.0))
            .w_full()
            .min_h(px(32.0))
            .p(px(4.0))
            .border_1()
            .border_color(theme.textbox_border)
            .rounded(MAIN_CONTROL_ROUNDING)
            .bg(theme.textbox_background)
            .text_sm()
            .cursor_text()
            .on_mouse_down(MouseButton::Left, {
                let focus = self.focus.clone();
                move |_, window, cx| focus.focus(window, cx)
            })
            .capture_action(cx.listener(|this, _: &Backspace, _, cx| {
                if this.query.is_empty()
                    && let Some(count) = this
                        .state
                        .read(cx)
                        .group(this.field)
                        .map(|group| group.chips.len())
                    && count > 0
                {
                    this.remove_chip(count - 1, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &Dismiss, window, cx| {
                if this.mode_menu_open {
                    this.mode_menu_open = false;
                } else if this.suggestions_open && !this.suggestions.is_empty() {
                    this.suggestions_open = false;
                } else {
                    window.blur(cx);
                }
                cx.notify();
            }))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap(px(4.0))
                    .flex_1()
                    .min_w(px(0.0))
                    .children(chip_elements)
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(70.0))
                            .h(px(22.0))
                            .px(px(4.0))
                            .pt(px(4.0))
                            .line_height(px(14.0))
                            .when(has_chips, |this| this.min_w(px(40.0)))
                            .child(self.input.clone()),
                    ),
            )
            .when(self.field.supports_match_all(), |this| {
                this.child(self.render_mode_selector(mode, chips.len(), &theme, cx))
            });

        div()
            .w_full()
            .child(field_box)
            .when(show_suggestions, |this| {
                this.child(self.render_suggestions(&theme, cx))
            })
    }
}

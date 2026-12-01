use std::{cell::RefCell, rc::Rc};

use gpui::{
    App, Div, ElementId, InteractiveElement, IntoElement, ParentElement, Pixels, RenderOnce,
    SharedString, StyleRefinement, Styled, TextRun, Window, div, px, relative, rems,
};

use crate::ui::{components::slider::slider, theme::Theme};

type ChangeHandler = dyn FnMut(f32, &mut Window, &mut App);
type RangeChangeHandler = dyn FnMut(f32, f32, &mut Window, &mut App);
type ValueFormatter = dyn Fn(f32) -> SharedString;

#[derive(IntoElement)]
pub struct LabeledSlider {
    id: ElementId,
    slider_id: Option<ElementId>,
    min: f32,
    max: f32,
    value: f32,
    default_value: Option<f32>,
    on_change: Option<Rc<RefCell<ChangeHandler>>>,
    /// The selected `(low, high)` pair when this is a double-ended slider.
    range: Option<(f32, f32)>,
    on_range_change: Option<Rc<RefCell<RangeChangeHandler>>>,
    step: Option<f32>,
    formatter: Rc<ValueFormatter>,
    div: Div,
}

impl LabeledSlider {
    pub fn slider_id(mut self, id: impl Into<ElementId>) -> Self {
        self.slider_id = Some(id.into());
        self
    }

    pub fn min(mut self, min: f32) -> Self {
        self.min = min;
        self
    }

    pub fn max(mut self, max: f32) -> Self {
        self.max = max;
        self
    }

    pub fn value(mut self, value: f32) -> Self {
        self.value = value;
        self
    }

    pub fn default_value(mut self, value: f32) -> Self {
        self.default_value = Some(value);
        self
    }

    pub fn on_change(
        mut self,
        on_change: impl FnMut(f32, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_change = Some(Rc::new(RefCell::new(on_change)));
        self
    }

    /// Makes this a double-ended slider selecting `low..=high`. Double-clicking it selects the
    /// whole range.
    pub fn range(mut self, low: f32, high: f32) -> Self {
        self.range = Some((low.min(high), high.max(low)));
        self
    }

    pub fn on_range_change(
        mut self,
        on_change: impl FnMut(f32, f32, &mut Window, &mut App) + 'static,
    ) -> Self {
        self.on_range_change = Some(Rc::new(RefCell::new(on_change)));
        self
    }

    /// Snaps reported values to multiples of `step` from the minimum.
    pub fn step(mut self, step: f32) -> Self {
        self.step = (step > 0.0).then_some(step);
        self
    }

    pub fn format_value(mut self, formatter: impl Fn(f32) -> SharedString + 'static) -> Self {
        self.formatter = Rc::new(formatter);
        self
    }
}

impl Styled for LabeledSlider {
    fn style(&mut self) -> &mut StyleRefinement {
        self.div.style()
    }
}

impl RenderOnce for LabeledSlider {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.global::<Theme>();
        let low = self.min.min(self.max);
        let high = self.min.max(self.max);
        let range = (high - low).max(f32::EPSILON);
        let normalize = move |value: f32| ((value.clamp(low, high) - low) / range).clamp(0.0, 1.0);
        let step = self.step;
        let denormalize = move |v: f32| {
            let value = low + ((high - low) * v);
            let value = match step {
                Some(step) => low + ((value - low) / step).round() * step,
                None => value,
            };
            value.clamp(low, high)
        };

        let formatter = self.formatter.clone();
        let min_text = (formatter)(low);
        let max_text = (formatter)(high);

        let slider_id = self
            .slider_id
            .clone()
            .unwrap_or_else(|| "labeled-slider-track".into());
        let base = slider().id(slider_id).w_full().h(px(8.0)).rounded(px(4.0));

        let (bubble_position, current_text, slider) = match self.range {
            Some((range_low, range_high)) => {
                let range_low = range_low.clamp(low, high);
                let range_high = range_high.clamp(low, high);
                let low_text = (formatter)(range_low);
                let high_text = (formatter)(range_high);
                let text: SharedString = if low_text == high_text {
                    low_text
                } else {
                    format!("{low_text} – {high_text}").into()
                };

                let mut slider = base.range(normalize(range_low), normalize(range_high));
                if let Some(on_change) = self.on_range_change.clone() {
                    let on_change_double = on_change.clone();
                    slider = slider
                        .on_range_change(move |a, b, window, cx| {
                            (on_change.borrow_mut())(denormalize(a), denormalize(b), window, cx);
                        })
                        .on_double_click(move |window, cx| {
                            (on_change_double.borrow_mut())(low, high, window, cx);
                        });
                }

                (
                    (normalize(range_low) + normalize(range_high)) / 2.0,
                    text,
                    slider,
                )
            }
            None => {
                let clamped = self.value.clamp(low, high);
                let mut slider = base.value(normalize(clamped));
                if let Some(on_change) = self.on_change.clone() {
                    let on_change_double = on_change.clone();
                    let default_value = self.default_value;
                    slider = slider
                        .on_change(move |v, window, cx| {
                            (on_change.borrow_mut())(denormalize(v), window, cx);
                        })
                        .on_double_click(move |window, cx| {
                            let fallback = low + ((high - low) * 0.5);
                            let reset_value = default_value.unwrap_or(fallback).clamp(low, high);
                            (on_change_double.borrow_mut())(reset_value, window, cx);
                        });
                }

                (normalize(clamped), (formatter)(clamped), slider)
            }
        };
        let bubble_position = bubble_position.clamp(0.0, 1.0);
        let bubble_width = bubble_width(&current_text, window);
        let half_bubble = bubble_width / 2.0;

        self.div
            .id(self.id)
            .flex()
            .flex_col()
            .child(
                div()
                    .relative()
                    .w_full()
                    .h(px(26.0))
                    .text_xs()
                    .text_color(theme.text_secondary)
                    .child(div().absolute().left(px(0.0)).top(px(4.0)).child(min_text))
                    .child(div().absolute().right(px(0.0)).top(px(4.0)).child(max_text))
                    .child(
                        div()
                            .absolute()
                            .left(px(0.0))
                            .right(px(0.0))
                            .top(px(0.0))
                            .flex()
                            .child(
                                div()
                                    .relative()
                                    .flex_basis(relative(bubble_position))
                                    .flex_shrink(1.0)
                                    .min_w(half_bubble)
                                    .child(
                                        div()
                                            .absolute()
                                            .top(px(0.0))
                                            .right(-half_bubble)
                                            .w(bubble_width)
                                            .flex()
                                            .justify_center()
                                            .whitespace_nowrap()
                                            .text_color(theme.text)
                                            .border_1()
                                            .border_color(theme.elevated_border_color)
                                            .bg(theme.elevated_background)
                                            .rounded(px(4.0))
                                            .py(px(1.0))
                                            .child(current_text),
                                    ),
                            )
                            .child(
                                div()
                                    .flex_basis(relative(1.0 - bubble_position))
                                    .flex_shrink(1.0)
                                    .min_w(half_bubble),
                            ),
                    ),
            )
            .child(slider)
    }
}

/// The width of the value bubble showing `text`: the text, 6px of padding and a 1px border
/// on each side.
fn bubble_width(text: &SharedString, window: &mut Window) -> Pixels {
    let style = window.text_style();
    let font_size = rems(0.75).to_pixels(window.rem_size());
    let run = TextRun {
        len: text.len(),
        font: style.font(),
        color: style.color,
        background_color: None,
        underline: None,
        strikethrough: None,
    };
    let line = window
        .text_system()
        .shape_line(text.clone(), font_size, &[run], None);

    (line.width + px(14.0)).ceil()
}

pub fn labeled_slider(id: impl Into<ElementId>) -> LabeledSlider {
    LabeledSlider {
        id: id.into(),
        slider_id: None,
        min: 0.0,
        max: 1.0,
        value: 0.0,
        default_value: None,
        on_change: None,
        range: None,
        on_range_change: None,
        step: None,
        formatter: Rc::new(|value| format!("{value:.2}").into()),
        div: div(),
    }
}

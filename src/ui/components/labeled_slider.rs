use std::{cell::RefCell, rc::Rc};

use gpui::{
    App, Context, CursorStyle, Div, ElementId, Entity, FocusHandle, InteractiveElement,
    IntoElement, MouseButton, ParentElement, Pixels, RenderOnce, SharedString, StyleRefinement,
    Styled, Subscription, TextRun, Window, actions, div, px, relative, rems,
};

use crate::ui::{
    components::{
        input::{EnrichedInputAction, TextInput},
        slider::slider,
    },
    theme::Theme,
};

actions!(labeled_slider, [CancelEdit]);

type ChangeHandler = dyn FnMut(f32, &mut Window, &mut App);
type RangeChangeHandler = dyn FnMut(f32, f32, &mut Window, &mut App);
type ValueFormatter = dyn Fn(f32) -> SharedString;
type ValueParser = dyn Fn(&str) -> Option<f32>;
/// Applies a value typed into field `index`: 0 for the value or the low end, 1 for the high end.
type CommitHandler = dyn Fn(usize, f32, Commit, &mut Window, &mut App);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Commit {
    /// While typing. Values outside the slider, or past the other end of a range, are partial
    /// input and are skipped rather than clamped.
    Live,
    /// When the edit is done. Values are clamped, and push the other end of a range along.
    Final,
}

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
    parser: Rc<ValueParser>,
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

    /// Reads a value typed into the value bubble. Defaults to [`parse_leading_number`].
    pub fn parse_value(mut self, parser: impl Fn(&str) -> Option<f32> + 'static) -> Self {
        self.parser = Rc::new(parser);
        self
    }
}

/// The first number in `text`, ignoring a unit after it.
pub fn parse_leading_number(text: &str) -> Option<f32> {
    let text = text.trim();
    let end = text
        .char_indices()
        .find(|(index, c)| {
            !(c.is_ascii_digit()
                || matches!(c, '.' | ',')
                || (*index == 0 && matches!(c, '-' | '+')))
        })
        .map_or(text.len(), |(index, _)| index);
    text[..end].replace(',', ".").parse().ok()
}

struct ValueField {
    input: Entity<TextInput>,
    focus: FocusHandle,
}

/// The editable values in a slider's bubble, kept across frames.
struct ValueEditor {
    /// The value, or the low and high ends of a range.
    fields: [ValueField; 2],
    parser: Rc<ValueParser>,
    /// Replaced on every render, so it applies values against the current state.
    commit: Option<Rc<CommitHandler>>,
    step: f32,
    /// The values the slider currently shows, refreshed on every render.
    values: [f32; 2],
    /// Fields being typed into, which renders leave alone.
    edited: [bool; 2],
    /// The values from before each edit, restored when it is cancelled.
    original: [f32; 2],
    _subscriptions: Vec<Subscription>,
}

impl ValueEditor {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut subscriptions = Vec::new();
        let fields = [0, 1].map(|index| Self::new_field(index, &mut subscriptions, window, cx));
        Self {
            fields,
            parser: Rc::new(parse_leading_number),
            commit: None,
            step: 1.0,
            values: [0.0; 2],
            edited: [false; 2],
            original: [0.0; 2],
            _subscriptions: subscriptions,
        }
    }

    fn new_field(
        index: usize,
        subscriptions: &mut Vec<Subscription>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> ValueField {
        let focus = cx.focus_handle();
        let this = cx.weak_entity();
        let handler = Box::new(
            move |action: EnrichedInputAction, window: &mut Window, cx: &mut App| {
                // the input is still being updated while it calls this handler
                let this = this.clone();
                window.defer(cx, move |window, cx| {
                    this.update(cx, |this, cx| this.input_action(index, action, window, cx))
                        .ok();
                });
            },
        );
        let input = TextInput::new(cx, focus.clone(), None, None, Some(handler));

        subscriptions.extend([
            // only typing emits, not `set_value`
            cx.subscribe_in(
                &input,
                window,
                move |this: &mut Self, _, _: &String, window, cx| this.typed(index, window, cx),
            ),
            // notifications sent while the window draws are dropped, and focus listeners run
            // during the draw
            cx.on_focus(&focus, window, move |_, window, cx| {
                cx.defer_in(window, move |this: &mut Self, _, cx| {
                    this.focused(index, cx)
                });
            }),
            cx.on_blur(&focus, window, move |_, window, cx| {
                cx.defer_in(window, move |this: &mut Self, window, cx| {
                    this.blurred(index, window, cx)
                });
            }),
        ]);

        ValueField { input, focus }
    }

    fn input_action(
        &mut self,
        index: usize,
        action: EnrichedInputAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            EnrichedInputAction::Accept => self.finish(index, window, cx),
            EnrichedInputAction::Previous => self.nudge(index, 1.0, window, cx),
            EnrichedInputAction::Next => self.nudge(index, -1.0, window, cx),
        }
    }

    fn focused(&mut self, index: usize, cx: &mut Context<Self>) {
        self.fields[index]
            .input
            .update(cx, |input, cx| input.select_all_text(cx));
    }

    fn blurred(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.finish(index, window, cx);
    }

    fn typed(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if !std::mem::replace(&mut self.edited[index], true) {
            self.original[index] = self.values[index];
        }
        self.apply(index, Commit::Live, window, cx);
        // resizes the bubble to the text
        cx.notify();
    }

    /// Applies the typed value for good and shows it as the slider formats it.
    fn finish(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if std::mem::take(&mut self.edited[index]) {
            self.apply(index, Commit::Final, window, cx);
        }
        cx.notify();
    }

    fn cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for index in 0..self.fields.len() {
            if std::mem::take(&mut self.edited[index])
                && let Some(commit) = self.commit.clone()
            {
                commit(index, self.original[index], Commit::Final, window, cx);
            }
        }
        cx.notify();
    }

    fn typed_value(&self, index: usize, cx: &App) -> Option<f32> {
        (self.parser)(&self.fields[index].input.read(cx).content).filter(|value| value.is_finite())
    }

    fn apply(&mut self, index: usize, mode: Commit, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(value) = self.typed_value(index, cx)
            && let Some(commit) = self.commit.clone()
        {
            commit(index, value, mode, window, cx);
        }
    }

    fn nudge(&mut self, index: usize, direction: f32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(value) = self.typed_value(index, cx) else {
            return;
        };
        if let Some(commit) = self.commit.clone() {
            self.edited[index] = false;
            commit(
                index,
                value + self.step * direction,
                Commit::Final,
                window,
                cx,
            );
            cx.notify();
        }
    }
}

impl Styled for LabeledSlider {
    fn style(&mut self) -> &mut StyleRefinement {
        self.div.style()
    }
}

impl RenderOnce for LabeledSlider {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let theme = cx.global::<Theme>().clone();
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
        let snap = move |value: f32| denormalize(normalize(value));

        let formatter = self.formatter.clone();
        let min_text = (formatter)(low);
        let max_text = (formatter)(high);

        let slider_id = self
            .slider_id
            .clone()
            .unwrap_or_else(|| "labeled-slider-track".into());
        let base = slider().id(slider_id).w_full().h(px(8.0)).rounded(px(4.0));

        let (bubble_position, values, texts, commit, slider): (
            _,
            _,
            Vec<SharedString>,
            Rc<CommitHandler>,
            _,
        ) = match self.range {
            Some((range_low, range_high)) => {
                let range_low = range_low.clamp(low, high);
                let range_high = range_high.clamp(low, high);

                let mut slider = base.range(normalize(range_low), normalize(range_high));
                let on_change = self.on_range_change.clone();
                if let Some(on_change) = on_change.clone() {
                    let on_change_double = on_change.clone();
                    slider = slider
                        .on_range_change(move |a, b, window, cx| {
                            (on_change.borrow_mut())(denormalize(a), denormalize(b), window, cx);
                        })
                        .on_double_click(move |window, cx| {
                            (on_change_double.borrow_mut())(low, high, window, cx);
                        });
                }
                let commit = move |index, value: f32, mode, window: &mut Window, cx: &mut App| {
                    let (a, b) = match mode {
                        Commit::Live => {
                            let in_range = if index == 0 {
                                (low..=range_high).contains(&value)
                            } else {
                                (range_low..=high).contains(&value)
                            };
                            if !in_range {
                                return;
                            }
                            let value = snap(value);
                            if index == 0 {
                                (value, range_high)
                            } else {
                                (range_low, value)
                            }
                        }
                        Commit::Final => {
                            let value = snap(value);
                            if index == 0 {
                                (value, range_high.max(value))
                            } else {
                                (range_low.min(value), value)
                            }
                        }
                    };
                    if let Some(on_change) = &on_change {
                        (on_change.borrow_mut())(a, b, window, cx);
                    }
                };

                (
                    (normalize(range_low) + normalize(range_high)) / 2.0,
                    [range_low, range_high],
                    vec![(formatter)(range_low), (formatter)(range_high)],
                    Rc::new(commit),
                    slider,
                )
            }
            None => {
                let clamped = self.value.clamp(low, high);
                let mut slider = base.value(normalize(clamped));
                let on_change = self.on_change.clone();
                if let Some(on_change) = on_change.clone() {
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
                let commit = move |_, value: f32, mode, window: &mut Window, cx: &mut App| {
                    if mode == Commit::Live && !(low..=high).contains(&value) {
                        return;
                    }
                    if let Some(on_change) = &on_change {
                        (on_change.borrow_mut())(snap(value), window, cx);
                    }
                };

                (
                    normalize(clamped),
                    [clamped, clamped],
                    vec![(formatter)(clamped)],
                    Rc::new(commit),
                    slider,
                )
            }
        };

        let editor =
            window.use_keyed_state((self.id.clone(), "value-editor"), cx, ValueEditor::new);
        let parser = self.parser.clone();
        let nudge_step = step.unwrap_or(range / 100.0);
        let edited = editor.update(cx, |editor, _| {
            editor.parser = parser;
            editor.commit = Some(commit);
            editor.values = values;
            editor.step = nudge_step;
            editor.edited
        });

        let fields = editor
            .read(cx)
            .fields
            .iter()
            .map(|field| (field.input.clone(), field.focus.clone()))
            .take(texts.len())
            .collect::<Vec<_>>();
        for (((input, _), text), edited) in fields.iter().zip(&texts).zip(edited) {
            if !edited && input.read(cx).content != *text {
                input.update(cx, |input, cx| input.set_value(cx, text.clone()));
            }
        }

        let field_texts = fields
            .iter()
            .map(|(input, _)| input.read(cx).content.clone())
            .collect::<Vec<_>>();
        let field_widths = field_texts
            .iter()
            .map(|text| text_width(text, window) + px(FIELD_PADDING))
            .collect::<Vec<_>>();
        let separator: SharedString = " – ".into();
        let separator_width = if fields.len() > 1 {
            text_width(&separator, window)
        } else {
            px(0.0)
        };
        // the text, 6px of padding and a 1px border on each side
        let bubble_width =
            (field_widths.iter().copied().fold(px(0.0), |a, b| a + b) + separator_width + px(14.0))
                .ceil();
        let half_bubble = bubble_width / 2.0;
        let bubble_position = bubble_position.clamp(0.0, 1.0);

        let field_elements = fields
            .into_iter()
            .zip(field_widths)
            .enumerate()
            .flat_map(|(index, ((input, focus), width))| {
                let separator =
                    (index > 0).then(|| div().child(separator.clone()).into_any_element());
                let field = div()
                    .id(("labeled-slider-field", index))
                    .key_context("LabeledSliderInput")
                    .w(width)
                    // the input pads its bottom for the caret; keep the bubble's height
                    .mb(px(-2.0))
                    .overflow_hidden()
                    .cursor(CursorStyle::IBeam)
                    .on_mouse_down(MouseButton::Left, {
                        let focus = focus.clone();
                        move |_, window, cx| focus.focus(window, cx)
                    })
                    .on_action({
                        let editor = editor.clone();
                        move |_: &CancelEdit, window, cx| {
                            editor.update(cx, |editor, cx| editor.cancel(window, cx));
                            window.blur(cx);
                        }
                    })
                    .child(input)
                    .into_any_element();
                separator.into_iter().chain(std::iter::once(field))
            })
            .collect::<Vec<_>>();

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
                                            .items_center()
                                            .justify_center()
                                            .whitespace_nowrap()
                                            .text_color(theme.text)
                                            .border_1()
                                            .border_color(theme.elevated_border_color)
                                            .bg(theme.elevated_background)
                                            .rounded(px(4.0))
                                            .py(px(1.0))
                                            .children(field_elements),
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

/// Room for the caret and the input's own padding.
const FIELD_PADDING: f32 = 3.0;

fn text_width(text: &SharedString, window: &mut Window) -> Pixels {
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
    window
        .text_system()
        .shape_line(text.clone(), font_size, &[run], None)
        .width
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
        parser: Rc::new(parse_leading_number),
        div: div(),
    }
}

#[cfg(test)]
mod tests {
    use super::parse_leading_number;

    #[test]
    fn parses_the_leading_number() {
        assert_eq!(parse_leading_number("42"), Some(42.0));
        assert_eq!(parse_leading_number(" +1.5 dB"), Some(1.5));
        assert_eq!(parse_leading_number("-3,5"), Some(-3.5));
        assert_eq!(parse_leading_number("250 px"), Some(250.0));
        assert_eq!(parse_leading_number("dB"), None);
        assert_eq!(parse_leading_number(""), None);
    }
}

use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

use gpui::*;

use crate::ui::theme::Theme;

type ClickHandler = dyn FnMut(f32, &mut Window, &mut App);
type RangeHandler = dyn FnMut(f32, f32, &mut Window, &mut App);
type DoubleClickHandler = dyn FnMut(&mut Window, &mut App);

/// The value(s) a slider displays and how changes are reported.
enum SliderMode {
    Single {
        value: f32,
        on_change: Option<Rc<RefCell<ClickHandler>>>,
    },
    /// A double-ended slider selecting `low..=high`.
    Range {
        low: f32,
        high: f32,
        on_change: Option<Rc<RefCell<RangeHandler>>>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RangeThumb {
    Low,
    High,
}

struct DragState {
    dragging: bool,
    last_change: Instant,
    value: f32,
    /// The thumb being dragged and the position of the opposite thumb when the drag began.
    thumb: RangeThumb,
    other: f32,
}

impl DragState {
    fn new() -> Self {
        Self {
            dragging: false,
            last_change: Instant::now(),
            value: 0.0,
            thumb: RangeThumb::Low,
            other: 0.0,
        }
    }

    /// The `(low, high)` pair produced by dragging the active thumb to `value`.
    fn range_for(&self, value: f32) -> (f32, f32) {
        match self.thumb {
            RangeThumb::Low => (value.min(self.other), self.other),
            RangeThumb::High => (self.other, value.max(self.other)),
        }
    }
}

pub struct Slider {
    pub(self) id: Option<ElementId>,
    pub(self) style: StyleRefinement,
    mode: SliderMode,
    pub(self) on_double_click: Option<Rc<RefCell<DoubleClickHandler>>>,
    pub(self) change_interval: Option<Duration>,
}

impl Slider {
    pub fn id(mut self, id: impl Into<ElementId>) -> Self {
        self.id = Some(id.into());
        self
    }

    pub fn value(mut self, value: f32) -> Self {
        if let SliderMode::Single { value: v, .. } = &mut self.mode {
            *v = value;
        }
        self
    }

    pub fn on_change(mut self, func: impl FnMut(f32, &mut Window, &mut App) + 'static) -> Self {
        if let SliderMode::Single { on_change, .. } = &mut self.mode {
            *on_change = Some(Rc::new(RefCell::new(func)));
        }
        self
    }

    /// Turns the slider into a double-ended range slider showing `low..=high`, both normalized
    /// to `0.0..=1.0`.
    pub fn range(mut self, low: f32, high: f32) -> Self {
        let on_change = match self.mode {
            SliderMode::Range { on_change, .. } => on_change,
            SliderMode::Single { .. } => None,
        };
        self.mode = SliderMode::Range {
            low: low.min(high),
            high: high.max(low),
            on_change,
        };
        self
    }

    /// Called with the new normalized `(low, high)` pair while a range slider is dragged.
    pub fn on_range_change(
        mut self,
        func: impl FnMut(f32, f32, &mut Window, &mut App) + 'static,
    ) -> Self {
        if let SliderMode::Range { on_change, .. } = &mut self.mode {
            *on_change = Some(Rc::new(RefCell::new(func)));
        }
        self
    }

    pub fn on_double_click(mut self, func: impl FnMut(&mut Window, &mut App) + 'static) -> Self {
        self.on_double_click = Some(Rc::new(RefCell::new(func)));
        self
    }

    pub fn change_interval(mut self, interval: Duration) -> Self {
        self.change_interval = Some(interval);
        self
    }

    fn change_handler(&self) -> Option<ChangeHandler> {
        match &self.mode {
            SliderMode::Single { on_change, .. } => on_change.clone().map(ChangeHandler::Single),
            SliderMode::Range { on_change, .. } => on_change.clone().map(ChangeHandler::Range),
        }
    }
}

#[derive(Clone)]
enum ChangeHandler {
    Single(Rc<RefCell<ClickHandler>>),
    Range(Rc<RefCell<RangeHandler>>),
}

impl ChangeHandler {
    /// Reports the pointer moving to `value`, given the current drag.
    fn emit(&self, state: &DragState, value: f32, window: &mut Window, cx: &mut App) {
        match self {
            ChangeHandler::Single(on_change) => (on_change.borrow_mut())(value, window, cx),
            ChangeHandler::Range(on_change) => {
                let (low, high) = state.range_for(value);
                (on_change.borrow_mut())(low, high, window, cx);
            }
        }
    }
}

impl Styled for Slider {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}

impl IntoElement for Slider {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for Slider {
    type RequestLayoutState = ();

    type PrepaintState = Hitbox;

    fn id(&self) -> Option<ElementId> {
        self.id.clone()
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.refine(&self.style);
        (window.request_layout(style, [], cx), ())
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        _: &mut App,
    ) -> Self::PrepaintState {
        let hitbox_bounds = bounds.extend(Edges {
            top: px(4.0),
            bottom: px(4.0),
            ..Default::default()
        });

        window.insert_hitbox(hitbox_bounds, HitboxBehavior::Normal)
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let theme = cx.global::<Theme>();
        let default_background = theme.slider_background;
        let default_foreground = theme.slider_foreground;

        let (fill_start, fill_end) = match self.mode {
            SliderMode::Single { value, .. } => (0.0, value),
            SliderMode::Range { low, high, .. } => (low, high),
        };
        let mut inner_bounds = bounds;
        inner_bounds.origin.x += bounds.size.width * fill_start;
        inner_bounds.size.width = bounds.size.width * (fill_end - fill_start).max(0.0);

        let mut corners = Corners::default();
        corners.refine(&self.style.corner_radii);

        window.set_cursor_style(CursorStyle::PointingHand, hitbox);

        window.paint_quad(quad(
            bounds,
            corners.to_pixels(window.rem_size()),
            self.style
                .background
                .clone()
                .and_then(|v| v.color())
                .unwrap_or(default_background.into()),
            Edges::all(px(0.0)),
            rgb(0x000000),
            BorderStyle::Solid,
        ));

        let mut borders = Edges::default();
        borders.refine(&self.style.border_widths);

        let foreground = self.style.text.color.unwrap_or(default_foreground.into());

        window.paint_quad(quad(
            inner_bounds,
            corners.to_pixels(window.rem_size()),
            foreground,
            borders.to_pixels(window.rem_size()),
            self.style.border_color.unwrap_or_default(),
            BorderStyle::Solid,
        ));

        let Some(handlers) = self.change_handler() else {
            return;
        };
        let on_double_click = self.on_double_click.clone();
        let change_interval = self.change_interval;
        let min_interval = change_interval.unwrap_or(Duration::from_millis(1));
        let range = match self.mode {
            SliderMode::Range { low, high, .. } => Some((low, high)),
            SliderMode::Single { .. } => None,
        };

        window.with_optional_element_state(
            id,
            move |v: Option<Option<Rc<RefCell<DragState>>>>, cx| {
                let drag_state = v
                    .flatten()
                    .unwrap_or_else(|| Rc::new(RefCell::new(DragState::new())));

                let value_at = move |position: Point<Pixels>| -> f32 {
                    let relative_x: f32 = (position.x - bounds.origin.x).into();
                    let width: f32 = bounds.size.width.into();
                    (relative_x / width).clamp(0.0, 1.0)
                };

                let drag_state_1 = drag_state.clone();
                let handlers_down = handlers.clone();
                let hitbox = hitbox.clone();

                cx.on_mouse_event(move |ev: &MouseDownEvent, _, window, cx| {
                    if !hitbox.is_hovered(window) {
                        return;
                    }

                    window.prevent_default();
                    cx.stop_propagation();

                    if ev.click_count == 2 {
                        if let Some(on_double_click) = on_double_click.as_ref() {
                            (on_double_click.borrow_mut())(window, cx);
                        }

                        drag_state_1.borrow_mut().dragging = false;
                        return;
                    }

                    let value = value_at(ev.position);
                    let mut state = drag_state_1.borrow_mut();
                    if let Some((low, high)) = range {
                        // grab whichever thumb is nearest, preferring the one on the side the
                        // pointer is on when both thumbs overlap
                        let grab_low = if (low - high).abs() < f32::EPSILON {
                            value <= low
                        } else {
                            (value - low).abs() <= (value - high).abs()
                        };
                        if grab_low {
                            state.thumb = RangeThumb::Low;
                            state.other = high;
                        } else {
                            state.thumb = RangeThumb::High;
                            state.other = low;
                        }
                    }

                    handlers_down.emit(&state, value, window, cx);
                    state.dragging = true;
                    state.last_change = Instant::now();
                    state.value = value;
                });

                let drag_state_2 = drag_state.clone();
                let handlers_move = handlers.clone();

                cx.on_mouse_event(move |ev: &MouseMoveEvent, _, window, cx| {
                    let mut state = drag_state_2.borrow_mut();
                    if !state.dragging {
                        return;
                    }

                    let value = value_at(ev.position);
                    state.value = value;

                    let now = Instant::now();
                    if now.duration_since(state.last_change) >= min_interval {
                        handlers_move.emit(&state, value, window, cx);
                        state.last_change = now;
                    }
                });

                let drag_state_3 = drag_state.clone();
                let flush_on_release = change_interval.is_some();

                cx.on_mouse_event(move |_ev: &MouseUpEvent, _, window, cx| {
                    let mut state = drag_state_3.borrow_mut();
                    if state.dragging && flush_on_release {
                        let value = state.value;
                        handlers.emit(&state, value, window, cx);
                    }
                    state.dragging = false;
                });

                ((), if id.is_some() { Some(drag_state) } else { None })
            },
        )
    }
}

pub fn slider() -> Slider {
    Slider {
        id: None,
        style: StyleRefinement::default(),
        mode: SliderMode::Single {
            value: 0.0,
            on_change: None,
        },
        on_double_click: None,
        change_interval: None,
    }
}

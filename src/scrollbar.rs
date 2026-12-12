//! A vertical scrollbar overlay driven by a [`ScrollHandle`].
//!
//! Place it absolutely over the right edge of a scroll container that tracks
//! the same handle. It hides itself when the content fits, and supports
//! dragging the thumb, clicking the track to jump, and wheel scrolling.
//!
//! It also smooths mouse-wheel scrolling of the container: wheel notches
//! glide to their destination instead of jumping. Trackpad scrolling is
//! already continuous and is left to the container.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    time::Instant,
};

use gpui::{
    App, Bounds, CursorStyle, DispatchPhase, ElementId, GlobalElementId, Hitbox, HitboxBehavior,
    LayoutId, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, ScrollDelta,
    ScrollEvent, ScrollHandle, Style, Window, fill, point, prelude::*, px, relative, rgb, size,
};

const MIN_THUMB_HEIGHT: Pixels = px(24.);
const TRACK_INSET_Y: Pixels = px(4.);
const THUMB_WIDTH: Pixels = px(6.);
/// Time constant of the wheel-scroll easing: after this long, about 63% of
/// the remaining distance has been covered.
const SMOOTH_SCROLL_TAU_SECS: f32 = 0.05;

/// State that must persist across frames. Keep one per scrollbar.
#[derive(Clone, Default)]
pub struct ScrollbarState {
    /// While dragging: the pointer's distance from the top of the thumb.
    drag_anchor: Rc<Cell<Option<Pixels>>>,
    smooth_scroll: Rc<RefCell<Option<SmoothScroll>>>,
}

/// An in-flight wheel scroll easing toward `target`.
struct SmoothScroll {
    target: Pixels,
    /// The offset this animation last set. If the handle's offset differs,
    /// something else scrolled (trackpad, thumb drag, autoscroll) and the
    /// animation yields to it.
    last_offset: Pixels,
    last_tick: Instant,
}

impl ScrollbarState {
    /// Moves the animation one frame closer to its target. Returns whether
    /// it still has distance to cover.
    fn advance_smooth_scroll(&self, handle: &ScrollHandle, max_offset: Pixels) -> bool {
        let mut slot = self.smooth_scroll.borrow_mut();
        let Some(anim) = slot.as_mut() else {
            return false;
        };
        let offset = handle.offset();
        if offset.y != anim.last_offset {
            *slot = None;
            return false;
        }

        let now = Instant::now();
        let elapsed = (now - anim.last_tick).as_secs_f32();
        let target = anim.target.min(px(0.)).max(-max_offset);
        let progress = 1. - (-elapsed / SMOOTH_SCROLL_TAU_SECS).exp();
        let mut next = offset.y + (target - offset.y) * progress;
        let done = (target - next).abs() < px(0.5);
        if done {
            next = target;
        }
        handle.set_offset(point(offset.x, next));

        if done {
            *slot = None;
        } else {
            anim.target = target;
            anim.last_offset = next;
            anim.last_tick = now;
        }
        !done
    }

    /// Retargets the animation by `delta`, starting one if needed.
    fn smooth_scroll_by(&self, handle: &ScrollHandle, max_offset: Pixels, delta: Pixels) {
        let offset = handle.offset().y;
        let mut slot = self.smooth_scroll.borrow_mut();
        // Keep accumulating notches while an animation is still on track.
        let base = match slot.as_ref() {
            Some(anim) if anim.last_offset == offset => anim.target,
            _ => offset,
        };
        let target = (base + delta).min(px(0.)).max(-max_offset);
        let last_tick = match slot.as_ref() {
            Some(anim) if anim.last_offset == offset => anim.last_tick,
            _ => Instant::now(),
        };
        *slot = Some(SmoothScroll {
            target,
            last_offset: offset,
            last_tick,
        });
    }
}

pub struct Scrollbar {
    handle: ScrollHandle,
    state: ScrollbarState,
}

impl Scrollbar {
    pub fn vertical(handle: &ScrollHandle, state: &ScrollbarState) -> Self {
        Self {
            handle: handle.clone(),
            state: state.clone(),
        }
    }
}

pub struct ScrollbarPrepaint {
    hitbox: Hitbox,
    track: Bounds<Pixels>,
    thumb: Bounds<Pixels>,
    max_offset: Pixels,
}

/// Scrolls so the thumb's top edge sits at `thumb_top`.
fn scroll_to_thumb_top(
    handle: &ScrollHandle,
    track: Bounds<Pixels>,
    thumb_height: Pixels,
    max_offset: Pixels,
    thumb_top: Pixels,
) {
    let travel = track.size.height - thumb_height;
    let fraction = if travel > px(0.) {
        ((thumb_top - track.top()) / travel).clamp(0., 1.)
    } else {
        0.
    };
    let offset = handle.offset();
    handle.set_offset(point(offset.x, -max_offset * fraction));
}

impl Element for Scrollbar {
    type RequestLayoutState = ();
    type PrepaintState = Option<ScrollbarPrepaint>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        let max_offset = self.handle.max_offset().y;
        let viewport_height = self.handle.bounds().size.height;
        if max_offset <= px(0.) || viewport_height <= px(0.) {
            return None;
        }

        let track = Bounds::new(
            point(bounds.left(), bounds.top() + TRACK_INSET_Y),
            size(bounds.size.width, bounds.size.height - TRACK_INSET_Y * 2.),
        );
        let content_height = viewport_height + max_offset;
        let thumb_height = (track.size.height * (viewport_height / content_height))
            .max(MIN_THUMB_HEIGHT)
            .min(track.size.height);
        let progress = (-self.handle.offset().y / max_offset).clamp(0., 1.);
        let thumb_top = track.top() + (track.size.height - thumb_height) * progress;
        let thumb = Bounds::new(
            point(bounds.right() - THUMB_WIDTH - px(3.), thumb_top),
            size(THUMB_WIDTH, thumb_height),
        );

        // Block clicks from reaching the text behind, but keep wheel scrolling.
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::BlockMouseExceptScroll);
        Some(ScrollbarPrepaint {
            hitbox,
            track,
            thumb,
            max_offset,
        })
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&gpui::InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        let Some(ScrollbarPrepaint {
            hitbox,
            track,
            thumb,
            max_offset,
        }) = prepaint.take()
        else {
            // Content fits: make sure a stale drag or animation doesn't linger.
            self.state.drag_anchor.set(None);
            self.state.smooth_scroll.borrow_mut().take();
            return;
        };

        // The thumb above was placed for this frame's content offset; step
        // the animation afterwards so the next frame shows both moved together.
        if self.state.advance_smooth_scroll(&self.handle, max_offset) {
            window.request_animation_frame();
        }

        // Intercept wheel notches over the content before the container
        // applies them as an instant jump.
        window.on_mouse_event({
            let handle = self.handle.clone();
            let state = self.state.clone();
            let line_height = window.line_height();
            move |event: &ScrollEvent, phase, window, cx| {
                let ScrollDelta::Lines(lines) = event.delta else {
                    return;
                };
                if phase != DispatchPhase::Capture
                    || lines.y == 0.
                    || lines.x != 0.
                    || !handle.bounds().contains(&event.position)
                {
                    return;
                }
                state.smooth_scroll_by(&handle, max_offset, line_height * lines.y);
                cx.stop_propagation();
                window.refresh();
            }
        });

        window.set_cursor_style(CursorStyle::Arrow, &hitbox);

        let dragging = self.state.drag_anchor.get().is_some();
        let hovered = hitbox.is_hovered(window);
        let thumb_hovered = hovered && thumb.contains(&window.mouse_position());
        let color = if dragging || thumb_hovered {
            rgb(0x9399b2)
        } else if hovered {
            rgb(0x7f849c)
        } else {
            rgb(0x585b70)
        };
        window.paint_quad(fill(thumb, color).corner_radii(THUMB_WIDTH / 2.));

        let thumb_height = thumb.size.height;

        window.on_mouse_event({
            let handle = self.handle.clone();
            let state = self.state.clone();
            let hitbox = hitbox.clone();
            move |event: &MouseDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble
                    || event.button != MouseButton::Left
                    || !hitbox.is_hovered(window)
                {
                    return;
                }
                let anchor = if thumb.contains(&event.position) {
                    event.position.y - thumb.top()
                } else {
                    // Clicking the track centers the thumb on the pointer.
                    let anchor = thumb_height / 2.;
                    scroll_to_thumb_top(
                        &handle,
                        track,
                        thumb_height,
                        max_offset,
                        event.position.y - anchor,
                    );
                    anchor
                };
                state.drag_anchor.set(Some(anchor));
                cx.stop_propagation();
                window.refresh();
            }
        });

        window.on_mouse_event({
            let handle = self.handle.clone();
            let state = self.state.clone();
            move |event: &MouseMoveEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble {
                    return;
                }
                if let Some(anchor) = state.drag_anchor.get() {
                    if event.pressed_button == Some(MouseButton::Left) {
                        scroll_to_thumb_top(
                            &handle,
                            track,
                            thumb_height,
                            max_offset,
                            event.position.y - anchor,
                        );
                        cx.stop_propagation();
                    } else {
                        state.drag_anchor.set(None);
                    }
                    window.refresh();
                } else {
                    // Repaint when the hover highlight changes.
                    let now_hovered = hitbox.is_hovered(window);
                    let now_thumb_hovered = now_hovered && thumb.contains(&event.position);
                    if now_hovered != hovered || now_thumb_hovered != thumb_hovered {
                        window.refresh();
                    }
                }
            }
        });

        window.on_mouse_event({
            let state = self.state.clone();
            move |_: &MouseUpEvent, phase, window, _cx| {
                if phase == DispatchPhase::Bubble && state.drag_anchor.take().is_some() {
                    window.refresh();
                }
            }
        });
    }
}

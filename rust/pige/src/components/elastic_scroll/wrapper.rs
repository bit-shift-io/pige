//! The wrapper widget that tracks touch and drives the bounce.

use std::time::Instant;

use iced::advanced::widget::operation::Scrollable;
use iced::advanced::widget::{Operation, Tree, tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, renderer};
use iced::{Element, Event, Length, Point, Rectangle, Size, Vector, touch, window};

use super::*;
use crate::Message;

#[derive(Debug, Clone, Copy)]
pub(crate) struct Scroller {
    pub(crate) bounds: Rectangle,
    pub(crate) content_bounds: Rectangle,
    pub(crate) translation: Vector,
}

#[derive(Default)]
pub(crate) struct Query {
    pub(crate) result: Option<Scroller>,
}

impl Operation for Query {
    fn traverse(&mut self, operate: &mut dyn FnMut(&mut dyn Operation<()>)) {
        if self.result.is_none() {
            operate(self);
        }
    }

    fn scrollable(
        &mut self,
        _id: Option<&iced::widget::Id>,
        bounds: Rectangle,
        content_bounds: Rectangle,
        translation: Vector,
        _state: &mut dyn Scrollable,
    ) {
        if self.result.is_none() {
            self.result = Some(Scroller {
                bounds,
                content_bounds,
                translation,
            });
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Axis {
    Vertical,
    Horizontal,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Touch {
    pub(crate) id: touch::Finger,
    pub(crate) start: Point,
    pub(crate) last: Point,
    pub(crate) axis: Option<Axis>,
    pub(crate) edge: Edge,
    pub(crate) raw: f32,
    /// The most recent move was fully outward (the list was clamped).
    pub(crate) overscrolled: bool,
}

#[derive(Default)]
pub(crate) struct State {
    pub(crate) touch: Option<Touch>,
    pub(crate) spring: Spring,
    pub(crate) released: bool,
    pub(crate) last_tick: Option<Instant>,
    pub(crate) viewport: Size,
    pub(crate) content_height: f32,
    pub(crate) translation_delta: f32,
    /// Velocity-proportional stretch, in logical pixels; folded into the spring
    /// when the finger leaves so the settle starts from the visible position.
    pub(crate) stretch: f32,
    /// Smoothed vertical finger speed in logical pixels per second.
    pub(crate) velocity: f32,
    pub(crate) last_move: Option<Instant>,
    /// Last nonzero logical movement of a fingerless fling.
    pub(crate) fling_delta: f32,
    pub(crate) fling_at: Option<Instant>,
}

impl State {
    pub(crate) fn reset(&mut self) {
        self.touch = None;
        self.spring.reset();
        self.released = false;
        self.last_tick = None;
        self.content_height = 0.0;
        self.translation_delta = 0.0;
        self.stretch = 0.0;
        self.velocity = 0.0;
        self.last_move = None;
        self.fling_delta = 0.0;
        self.fling_at = None;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum End {
    Top,
    Bottom,
}

/// A flick that reached an end may still be moving; only a frame this close
/// to the last logical movement counts as the arrival.
pub(crate) const FLING_WINDOW: std::time::Duration = std::time::Duration::from_millis(90);
/// Cap on the rebound speed injected when a fling hits an end.
pub(crate) const KICK_LIMIT: f32 = 2.5;
/// A released finger must be moving at least this fast to keep momentum.
pub(crate) const RELEASE_FLING: f32 = 260.0;
/// Frames longer than this are treated as a hitch, not a readable speed.
pub(crate) const VELOCITY_WINDOW: f32 = 0.12;

/// A drag slower than this (logical pixels per second) produces no stretch.
pub(crate) const SPEED_FLOOR: f32 = 120.0;
/// How quickly the lag approaches its cap; larger is more eager.
pub(crate) const EAGERNESS: f32 = 8.0;

/// Bounded, signed lag for a scroll speed, in logical pixels per second.
/// Adapted from qlaunch's `stretch::lag`.
pub(crate) fn lag(speed: f32, limit: f32) -> f32 {
    if !speed.is_finite() || !limit.is_finite() || limit <= 0.0 || speed.abs() < SPEED_FLOOR {
        return 0.0;
    }
    speed.signum() * limit * (1.0 - (-speed.abs() / (limit * EAGERNESS)).exp())
}

/// Whether the scroller is clamped at the given end.
pub(crate) fn at_end(scroller: Scroller, end: End) -> bool {
    let slack = 1.0;
    match end {
        End::Top => scroller.translation.y <= slack,
        End::Bottom => {
            scroller.translation.y
                >= scroller.content_bounds.height - scroller.bounds.height - slack
        }
    }
}

pub(crate) fn outward_delta(end: End, finger_delta: f32, translation_delta: f32) -> f32 {
    // Translation grows as the content scrolls down, so a finger moving up
    // (negative) is consumed by a positive translation delta. Adding them
    // leaves only the movement the clamped scroller could not use.
    let residual = finger_delta + translation_delta;
    match end {
        End::Top => residual.max(0.0),
        End::Bottom => residual.min(0.0),
    }
}

pub(crate) struct Wrapper<'a> {
    pub(crate) scroller: Element<'a, Message>,
    pub(crate) motion: Motion,
    pub(crate) policy: Policy,
}

/// Wrap a fully configured vertical scroller. The wrapper forwards every
/// operation and event; it only observes and decorates.
pub(crate) fn wrap<'a>(
    scroller: Element<'a, Message>,
    motion: Motion,
    policy: Policy,
) -> Element<'a, Message> {
    if !ENABLED {
        return scroller;
    }
    wrap_unconditional(scroller, motion, policy)
}

/// The retained wrapper construction, shared by [`wrap`] and by the tests that
/// keep the implementation covered while the feature is switched off.
pub(crate) fn wrap_unconditional<'a>(
    scroller: Element<'a, Message>,
    motion: Motion,
    policy: Policy,
) -> Element<'a, Message> {
    Element::new(Wrapper {
        scroller,
        motion,
        policy,
    })
}

impl Wrapper<'_> {
    pub(crate) fn query(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
    ) -> Option<Scroller> {
        let mut query = Query::default();
        self.scroller
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, &mut query);
        query.result
    }

    pub(crate) fn press(
        &self,
        state: &mut State,
        scroller: Scroller,
        id: touch::Finger,
        position: Point,
    ) {
        if self.policy == Policy::Disabled
            || state.touch.is_some()
            || !scroller.bounds.contains(position)
        {
            return;
        }
        let limit = displacement_limit(scroller.bounds.height);
        let raw = state.spring.interrupt(limit);
        state.touch = Some(Touch {
            id,
            start: position,
            last: position,
            axis: None,
            edge: Edge::None,
            raw,
            overscrolled: false,
        });
        state.velocity = 0.0;
        state.last_move = None;
        state.fling_delta = 0.0;
        state.fling_at = None;
        // A settling animation keeps ticking under the new finger until it
        // actually pulls, so a cancelled gesture cannot freeze the bounce.
        state.last_tick = None;
    }

    pub(crate) fn moved(&self, state: &mut State, id: touch::Finger, position: Point) {
        let Some(mut touch) = state.touch else {
            return;
        };
        if touch.id != id {
            return;
        }
        let delta = position - touch.last;
        touch.last = position;
        let total = position - touch.start;
        let now = Instant::now();
        if let Some(last) = state.last_move {
            let seconds = (now - last).as_secs_f32();
            if seconds > 0.0 && seconds < VELOCITY_WINDOW {
                state.velocity = state.velocity * 0.6 + (delta.y / seconds) * 0.4;
            }
        }
        state.last_move = Some(now);
        if touch.axis.is_none() {
            if total.x.abs() >= AXIS_SLOP && total.x.abs() > total.y.abs() {
                touch.axis = Some(Axis::Horizontal);
            } else if total.y.abs() >= AXIS_SLOP {
                touch.axis = Some(Axis::Vertical);
                touch.edge = if total.y > 0.0 {
                    Edge::Top
                } else {
                    Edge::Bottom
                };
            }
        }
        if touch.axis != Some(Axis::Vertical) || touch.edge == Edge::None {
            state.touch = Some(touch);
            return;
        }
        if matches!(self.policy, Policy::LauncherTop | Policy::PullToRefresh)
            && touch.edge == Edge::Top
        {
            return;
        }
        // A reorder grip, slider, or other drag owner keeps its gesture: until
        // the scroller has cancelled that press there is nothing to bounce.
        if !self.motion.scroller_owns() {
            state.touch = Some(touch);
            return;
        }
        let end = match touch.edge {
            Edge::Top => End::Top,
            Edge::Bottom => End::Bottom,
            Edge::None => return,
        };
        let residual = outward_delta(end, delta.y, state.translation_delta);
        touch.overscrolled = residual != 0.0;
        touch.raw += residual;
        touch.raw = match end {
            End::Top => touch.raw.max(0.0),
            End::Bottom => touch.raw.min(0.0),
        };
        let limit = displacement_limit(state.viewport.height);
        state.spring.pull(touch.raw, limit);
        // A list that is actually moving also stretches with its speed, even
        // in the middle where the edge spring stays at rest.
        state.stretch = if state.translation_delta.abs() > 0.5 {
            lag(state.velocity, limit)
        } else {
            0.0
        };
        let visual = (state.spring.position() + state.stretch).clamp(-limit, limit);
        state.touch = Some(touch);
        state.released = false;
        state.last_tick = None;
        self.motion.set(visual, touch.edge);
    }

    pub(crate) fn release(&self, state: &mut State, id: Option<touch::Finger>) {
        let Some(touch) = state.touch else {
            return;
        };
        if id.is_some_and(|id| id != touch.id) {
            return;
        }
        state.touch = None;
        // Start the settle from what is on screen: fold the velocity stretch
        // into the spring so the rebound has no visible jump.
        if state.stretch != 0.0 {
            let limit = displacement_limit(state.viewport.height);
            let total = state.spring.position() + state.stretch;
            state.spring.pull(raw_for(total, limit), limit);
            state.stretch = 0.0;
        }
        // A fast flick keeps its momentum so a quick overscroll springs back
        // instead of stopping flat.
        if touch.edge != Edge::None && touch.overscrolled {
            let limit = displacement_limit(state.viewport.height);
            let outward = match touch.edge {
                Edge::Top => state.velocity.max(0.0),
                Edge::Bottom => state.velocity.min(0.0),
                Edge::None => 0.0,
            };
            if outward.abs() >= RELEASE_FLING && limit > 0.0 {
                let room = (limit - state.spring.position().abs()).max(0.0);
                let cap = room * OMEGA * KICK_LIMIT;
                state.spring.kick(outward.signum() * outward.abs().min(cap));
            }
        }
        if state.spring.position() != 0.0 || state.spring.velocity() != 0.0 {
            state.released = true;
            state.last_tick = None;
        } else {
            state.released = false;
            self.motion.clear();
        }
    }

    /// A fingerless fling reaches the logical end without any touch events.
    /// Detect that arrival and give it the same springy rebound.
    pub(crate) fn fling_frame(
        &self,
        state: &mut State,
        now: Instant,
        scroller: Option<Scroller>,
        shell: &mut Shell<'_, Message>,
    ) {
        if state.touch.is_some() || state.released {
            return;
        }
        if state.translation_delta.abs() > 0.5 {
            state.fling_delta = state.translation_delta;
            state.fling_at = Some(now);
            return;
        }
        let Some(at) = state.fling_at.take() else {
            return;
        };
        let Some(scroller) = scroller else {
            return;
        };
        let seconds = (now - at).as_secs_f32();
        if !(0.0..=FLING_WINDOW.as_secs_f32()).contains(&seconds) {
            return;
        }
        let end = if state.fling_delta > 0.0 {
            End::Bottom
        } else {
            End::Top
        };
        if !at_end(scroller, end) {
            return;
        }
        let limit = displacement_limit(scroller.bounds.height);
        if limit <= 0.0 {
            return;
        }
        let speed =
            (state.fling_delta.abs() / seconds.max(1.0 / 240.0)).min(limit * OMEGA * KICK_LIMIT);
        let velocity = match end {
            End::Bottom => -speed,
            End::Top => speed,
        };
        let edge = match end {
            End::Bottom => Edge::Bottom,
            End::Top => Edge::Top,
        };
        state.spring.kick(velocity);
        if state.spring.tick(1.0 / 120.0) {
            state.released = true;
            state.last_tick = Some(now);
            self.motion.set(state.spring.position(), edge);
            shell.request_redraw();
        }
    }

    pub(crate) fn settle(&self, state: &mut State, now: Instant) {
        if !state.released {
            return;
        }
        let seconds = state
            .last_tick
            .map_or(0.0, |last| (now - last).as_secs_f32());
        state.last_tick = Some(now);
        if state.spring.tick(seconds) {
            self.motion
                .set(state.spring.position(), self.motion.values().edge);
        } else {
            state.released = false;
            self.motion.clear();
        }
    }
}

impl Widget<Message, iced::Theme, iced::Renderer> for Wrapper<'_> {
    fn size(&self) -> Size<Length> {
        self.scroller.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.scroller.as_widget().size_hint()
    }

    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.scroller)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.scroller));
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let node = self
            .scroller
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits);
        let state = tree.state.downcast_mut::<State>();
        if state.viewport != node.size() {
            state.reset();
            state.viewport = node.size();
            self.motion.clear();
        }
        node
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        // Programmatic scrolling moves the logical position without a touch;
        // any visual displacement from before that move is now stale.
        let before = self.query(tree, layout, renderer);
        self.scroller
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
        let after = self.query(tree, layout, renderer);
        if let (Some(before), Some(after)) = (before, after) {
            let moved = (after.translation.y - before.translation.y).abs() > 0.5;
            let state = tree.state.downcast_mut::<State>();
            if moved && state.touch.is_none() {
                state.reset();
                self.motion.clear();
            }
        }
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let before = self.query(tree, layout, renderer);
        self.scroller.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
        let after = self.query(tree, layout, renderer);
        let state = tree.state.downcast_mut::<State>();

        if let (Some(before), Some(after)) = (before, after) {
            state.translation_delta = after.translation.y - before.translation.y;
            if state.content_height != after.content_bounds.height {
                if state.touch.is_none() {
                    state.reset();
                    self.motion.clear();
                }
                state.content_height = after.content_bounds.height;
            }
        }

        match event {
            Event::Touch(touch::Event::FingerPressed { id, position }) => {
                if let Some(scroller) = after {
                    self.press(state, scroller, *id, *position);
                }
            }
            Event::Touch(touch::Event::FingerMoved { id, position }) => {
                self.moved(state, *id, *position);
                if state.touch.is_some_and(|touch| {
                    touch.axis == Some(Axis::Vertical) && touch.edge != Edge::None
                }) {
                    shell.request_redraw();
                }
            }
            Event::Touch(
                touch::Event::FingerLifted { id, .. } | touch::Event::FingerLost { id, .. },
            ) => {
                self.release(state, Some(*id));
                if state.released {
                    shell.request_redraw();
                }
            }
            Event::Window(window::Event::RedrawRequested(now)) => {
                self.settle(state, *now);
                if state.released {
                    shell.request_redraw();
                }
                self.fling_frame(state, *now, after, shell);
            }
            Event::Mouse(mouse::Event::WheelScrolled { .. }) => {
                if state.touch.is_none() {
                    state.reset();
                    self.motion.clear();
                }
            }
            _ => {
                // A wheel, fling, or programmatic scroll moved the list:
                // visual feedback must not fight the new logical position.
                if state.touch.is_none() && state.translation_delta.abs() > 0.5 {
                    state.reset();
                    self.motion.clear();
                }
            }
        }
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut iced::Renderer,
        theme: &iced::Theme,
        style: &renderer::Style,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        self.scroller.as_widget().draw(
            &tree.children[0],
            renderer,
            theme,
            style,
            layout,
            cursor,
            viewport,
        );
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        viewport: &Rectangle,
        renderer: &iced::Renderer,
    ) -> mouse::Interaction {
        self.scroller.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'a>(
        &'a mut self,
        tree: &'a mut Tree,
        layout: Layout<'a>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<iced::advanced::overlay::Element<'a, Message, iced::Theme, iced::Renderer>> {
        self.scroller.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

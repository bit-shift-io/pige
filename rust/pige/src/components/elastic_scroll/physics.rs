//! Motion state, springs and the resistance maths behind the elastic overscroll.

use std::sync::{Arc, Mutex};

use iced::Rectangle;

/// Feature switch for the elastic overscroll and velocity stretch.
///
/// The implementation is retained below; `wrap` is the only production entry
/// point, so returning the scroller unchanged switches off the bounce, the row
/// spread and the stretch together. Set this to `true` to restore them.
pub(crate) const ENABLED: bool = true;

/// Upper bound on the visual displacement, in logical pixels.
pub(crate) const MAX_DISPLACEMENT: f32 = 48.0;
/// The bounce is also bounded relative to a short viewport.
pub(crate) const VIEWPORT_FRACTION: f32 = 0.10;
/// Critically damped spring frequency.
pub(crate) const OMEGA: f32 = 15.0;
/// Longest frame integrated at once; a stalled frame must not overshoot.
pub(crate) const MAX_TICK: f32 = 0.032;
/// Vertical movement needed before deciding the gesture axis.
pub(crate) const AXIS_SLOP: f32 = 18.0;
/// A settled spring snaps to exactly zero below these thresholds.
pub(crate) const REST_POSITION: f32 = 0.05;
pub(crate) const REST_VELOCITY: f32 = 0.5;
/// How much of the pull moves the whole content; rows take the rest.
pub(crate) const BOUNCE_SHARE: f32 = 0.75;
/// Content stops accepting presses once it is visibly displaced.
pub(crate) const MOVING: f32 = 0.5;

/// Which clamped end the current feedback belongs to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Edge {
    #[default]
    None,
    Top,
    Bottom,
}

/// When a scroller may produce edge feedback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Policy {
    /// Both ends.
    #[allow(dead_code)]
    Normal,
    /// The launcher grid keeps the top edge for pull-down search.
    #[allow(dead_code)]
    LauncherTop,
    /// The message list keeps the top edge for pull-to-refresh.
    PullToRefresh,
    /// Preview pages and other input-gated scrollers.
    Disabled,
}

/// The visual state shared by the wrapper, its content and its rows.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(crate) struct Values {
    /// Signed total displacement; positive is downward.
    pub(crate) total: f32,
    pub(crate) edge: Edge,
}

impl Values {
    pub(crate) fn bounce(self) -> f32 {
        self.total * BOUNCE_SHARE
    }

    pub(crate) fn spread(self) -> f32 {
        self.total * (1.0 - BOUNCE_SHARE)
    }

    pub(crate) fn moving(self) -> bool {
        self.total.abs() > MOVING
    }
}

/// Who owns the current touch drag.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Owner {
    /// The inner scroller is scrolling or has cancelled the widget under the
    /// finger; outward movement may feed the bounce.
    #[default]
    Scroller,
    /// A widget that captures its own moves (a reorder grip, slider, text
    /// selection) is driving the gesture; the bounce must stay out of the way.
    Child,
}

#[derive(Debug, Default)]
pub(crate) struct Shared {
    pub(crate) values: Values,
    pub(crate) owner: Owner,
}

/// Cloneable handle to one scroll region's visual state.
#[derive(Debug, Clone, Default)]
pub(crate) struct Motion {
    pub(crate) shared: Arc<Mutex<Shared>>,
}

impl Motion {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn values(&self) -> Values {
        self.shared
            .lock()
            .map(|shared| shared.values)
            .unwrap_or_default()
    }

    pub(crate) fn set(&self, total: f32, edge: Edge) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.values = Values {
                total: if total.is_finite() { total } else { 0.0 },
                edge,
            };
        }
    }

    pub(crate) fn clear(&self) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.values = Values::default();
        }
    }

    pub(crate) fn begin_gesture(&self, scroller_owns: bool) {
        if let Ok(mut shared) = self.shared.lock() {
            shared.owner = if scroller_owns {
                Owner::Scroller
            } else {
                Owner::Child
            };
        }
    }

    pub(crate) fn scroller_owns(&self) -> bool {
        self.shared
            .lock()
            .map(|shared| shared.owner == Owner::Scroller)
            .unwrap_or(true)
    }
}

/// Rows spread away from the touched end, never beyond the displacement.
pub(crate) fn row_offset(values: Values, row: Rectangle, viewport: Rectangle) -> f32 {
    if values.total == 0.0 || !viewport.height.is_finite() || viewport.height <= 0.0 {
        return 0.0;
    }
    let from_edge = match values.edge {
        Edge::Top => (row.y - viewport.y) / viewport.height,
        Edge::Bottom => (viewport.y + viewport.height - (row.y + row.height)) / viewport.height,
        Edge::None => return 0.0,
    };
    values.spread() * from_edge.clamp(0.0, 1.0)
}

pub(crate) fn displacement_limit(viewport_height: f32) -> f32 {
    if !viewport_height.is_finite() || viewport_height <= 0.0 {
        return 0.0;
    }
    MAX_DISPLACEMENT.min(viewport_height * VIEWPORT_FRACTION)
}

/// Resisted displacement for a raw outward pull.
pub(crate) fn resistance(raw: f32, limit: f32) -> f32 {
    if !raw.is_finite() || !limit.is_finite() || limit <= 0.0 {
        return 0.0;
    }
    let sign = raw.signum();
    let magnitude = limit * (1.0 - (-raw.abs() / limit).exp());
    sign * magnitude
}

/// Inverse of [`resistance`], used to continue smoothly when a new touch
/// interrupts a settling animation.
pub(crate) fn raw_for(position: f32, limit: f32) -> f32 {
    if position == 0.0 || limit <= 0.0 {
        return 0.0;
    }
    let ratio = (position.abs() / limit).min(0.999);
    position.signum() * (-(1.0 - ratio).ln()) * limit
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Spring {
    pub(crate) position: f32,
    pub(crate) velocity: f32,
}

impl Spring {
    pub(crate) fn position(self) -> f32 {
        self.position
    }

    /// Follow the finger with bounded resistance.
    pub(crate) fn pull(&mut self, raw: f32, limit: f32) {
        self.position = resistance(raw, limit);
        self.velocity = 0.0;
    }

    /// Resume from the current visual position without a jump.
    pub(crate) fn interrupt(&mut self, limit: f32) -> f32 {
        self.velocity = 0.0;
        raw_for(self.position, limit)
    }

    /// Sign of the current rebound speed; zero once settled.
    pub(crate) fn velocity(self) -> f32 {
        self.velocity
    }

    /// Start a rebound with an initial outward speed (a flick that ran past
    /// the end of the list while the finger was already gone).
    pub(crate) fn kick(&mut self, velocity: f32) {
        if velocity.is_finite() {
            self.velocity = velocity;
        }
    }

    /// Advance the release animation. Returns whether it is still moving.
    pub(crate) fn tick(&mut self, seconds: f32) -> bool {
        if !seconds.is_finite() || seconds <= 0.0 {
            return self.position != 0.0;
        }
        let dt = seconds.min(MAX_TICK);
        let acceleration = -OMEGA * OMEGA * self.position - 2.0 * OMEGA * self.velocity;
        self.velocity += acceleration * dt;
        self.position += self.velocity * dt;
        if !self.position.is_finite() || !self.velocity.is_finite() {
            self.reset();
            return false;
        }
        if self.position.abs() <= REST_POSITION && self.velocity.abs() <= REST_VELOCITY {
            self.reset();
            return false;
        }
        true
    }

    pub(crate) fn reset(&mut self) {
        self.position = 0.0;
        self.velocity = 0.0;
    }
}

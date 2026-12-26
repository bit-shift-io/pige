//! An indeterminate indicator that animates itself: it repaints on its own
//! schedule instead of being driven by shell messages.
use iced::widget::canvas::{self, Canvas, Path, Stroke};
use std::time::{Duration, Instant};

use iced::{Element, Rectangle, Renderer, Theme, mouse, window};

use crate::{message::Message, theme};

/// How fast the arc turns, in radians per second.
const TURN_RATE: f32 = 4.0;
/// Repaint cadence. The spinner schedules its own frames, so no message is
/// sent and the view is neither rebuilt nor laid out while it turns.
const FRAME: Duration = Duration::from_millis(33);

struct Spinner;

/// The spinner's own clock: when it first drew and the time of the latest
/// frame, so rotation follows real time whatever the frame rate.
#[derive(Default)]
struct Clock {
    origin: Option<Instant>,
    now: Option<Instant>,
}

impl Clock {
    fn rotation(&self) -> f32 {
        match (self.origin, self.now) {
            (Some(origin), Some(now)) => now.duration_since(origin).as_secs_f32() * TURN_RATE,
            _ => 0.0,
        }
    }
}

impl canvas::Program<Message> for Spinner {
    type State = Clock;

    fn update(
        &self,
        clock: &mut Clock,
        event: &iced::Event,
        _: Rectangle,
        _: mouse::Cursor,
    ) -> Option<canvas::Action<Message>> {
        let iced::Event::Window(window::Event::RedrawRequested(now)) = event else {
            return None;
        };
        clock.origin.get_or_insert(*now);
        clock.now = Some(*now);
        Some(canvas::Action::request_redraw_at(*now + FRAME))
    }

    fn draw(
        &self,
        clock: &Clock,
        renderer: &Renderer,
        _: &Theme,
        bounds: Rectangle,
        _: mouse::Cursor,
    ) -> Vec<canvas::Geometry> {
        let palette = theme::active();
        let mut frame = canvas::Frame::new(renderer, bounds.size());
        let radius = bounds.width.min(bounds.height) / 2.0 - 2.0;
        let rotation = clock.rotation();
        let arc = Path::new(|path| {
            // A 270-degree arc whose start turns with the clock.
            for step in 0..=48 {
                let angle = rotation + step as f32 * std::f32::consts::TAU * 0.75 / 48.0;
                let point = iced::Point::new(
                    frame.center().x + radius * angle.cos(),
                    frame.center().y + radius * angle.sin(),
                );
                if step == 0 {
                    path.move_to(point);
                } else {
                    path.line_to(point);
                }
            }
        });
        frame.stroke(
            &arc,
            Stroke::default()
                .with_color(palette.on_surface_variant)
                .with_width(palette.metrics.focus_width),
        );
        vec![frame.into_geometry()]
    }
}

/// The body spinner: a small indeterminate arc sized from the palette.
pub fn spinner() -> Element<'static, Message> {
    spinner_sized(theme::active().space.lg)
}

/// A spinner sized for an app-bar/toolbar slot: it fills a touch target so
/// swapping it for an icon button never changes the bar layout. Shared so the
/// list app bar and any future toolbar show the same shape.
pub fn toolbar_spinner() -> Element<'static, Message> {
    let palette = theme::active();
    iced::widget::container(spinner_sized(palette.metrics.icon_size))
        .center(palette.metrics.touch_target)
        .into()
}

/// An indeterminate spinner with an explicit diameter.
fn spinner_sized(size: f32) -> Element<'static, Message> {
    Canvas::new(Spinner).width(size).height(size).into()
}

#[cfg(test)]
mod tests {
    /// The toolbar spinner must occupy exactly one touch target, so swapping it
    /// for the refresh icon button never changes the app bar layout.
    #[test]
    #[ignore = "requires a headless wgpu adapter; run explicitly with --ignored"]
    fn toolbar_spinner_fills_a_touch_target() {
        use crate::theme;
        use iced::Size;
        use iced::advanced::{layout, widget::Tree};

        let renderer = crate::test_support::headless_renderer();
        let mut element = super::toolbar_spinner();
        let mut tree = Tree::new(&element);
        let node = element.as_widget_mut().layout(
            &mut tree,
            &renderer,
            &layout::Limits::new(Size::ZERO, Size::new(400.0, 400.0)),
        );
        let target = theme::active().metrics.touch_target;
        assert_eq!(node.size().width, target);
        assert_eq!(node.size().height, target);
    }
}

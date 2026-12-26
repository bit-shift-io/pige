//! An app bar that scrolls away with its list and slides back on reversal.
//!
//! Scrolling toward older mail moves the bar off the top at the scroll's own
//! speed. The first real scroll back up starts a short timed slide-in, from
//! anywhere in the list, so the bar never depends on reaching the top.
//!
//! This is the state machine only; the caller feeds it scroll offsets and
//! draws the bar `hidden` pixels above its resting place.

use std::time::{Duration, Instant};

use iced::widget::{container, space};
use iced::{Element, Fill};

use crate::Message;

/// How long the slide-in takes.
const REVEAL: Duration = Duration::from_millis(180);
/// Upward travel needed before the bar returns, so finger jitter while
/// scrolling down does not trigger it.
const REVERSE_TRAVEL: f32 = 6.0;

#[derive(Debug, Clone, Copy)]
struct Reveal {
    from: f32,
    start: Instant,
}

/// How far a bar has scrolled off the top of its list.
#[derive(Debug, Clone, Default)]
pub struct CollapsingBar {
    hidden: f32,
    offset: f32,
    reverse: f32,
    reveal: Option<Reveal>,
}

impl CollapsingBar {
    /// Feed the list's new vertical scroll offset. `height` is the bar's
    /// resting height, the most it can hide.
    pub fn scrolled(&mut self, offset: f32, height: f32, now: Instant) {
        let delta = offset - self.offset;
        self.offset = offset;
        if offset <= 0.0 {
            self.reset();
            return;
        }
        if delta > 0.0 {
            // Scrolling on: carry on from wherever a half-done slide-in is.
            self.hidden = self.hidden(now);
            self.reveal = None;
            self.reverse = 0.0;
            self.hidden = (self.hidden + delta).min(height);
        } else if delta < 0.0 {
            self.reverse -= delta;
            if self.reverse >= REVERSE_TRAVEL && self.reveal.is_none() && self.hidden > 0.0 {
                self.reveal = Some(Reveal {
                    from: self.hidden,
                    start: now,
                });
            }
        }
    }

    /// Pixels of the bar currently above the top edge.
    pub fn hidden(&self, now: Instant) -> f32 {
        match self.reveal {
            None => self.hidden,
            Some(Reveal { from, start }) => {
                let t = (now.saturating_duration_since(start).as_secs_f32() / REVEAL.as_secs_f32())
                    .clamp(0.0, 1.0);
                from * (1.0 - ease_out(t))
            }
        }
    }

    /// Whether a slide-in is running and needs frame ticks.
    pub fn animating(&self) -> bool {
        self.reveal.is_some()
    }

    /// Advance the slide-in; settles it once the time is up.
    pub fn tick(&mut self, now: Instant) {
        if let Some(Reveal { start, .. }) = self.reveal
            && now.saturating_duration_since(start) >= REVEAL
        {
            self.hidden = 0.0;
            self.reveal = None;
        }
    }

    /// Show the bar at once, e.g. at the top of the list.
    pub fn reset(&mut self) {
        self.hidden = 0.0;
        self.reverse = 0.0;
        self.reveal = None;
    }
}

/// Draw `bar` (of resting `height`) with `hidden` pixels above the top edge:
/// the box shrinks from the top and the bar stays pinned to its bottom. Put
/// this in a `stack!` over the list, whose content starts with [`inset`].
pub fn floating<'a>(bar: Element<'a, Message>, height: f32, hidden: f32) -> Element<'a, Message> {
    container(bar)
        .width(Fill)
        // `align_bottom` would also reset the height, so set the alignment alone.
        .height((height - hidden).max(0.0))
        .align_y(iced::alignment::Vertical::Bottom)
        .clip(true)
        .into()
}

/// The gap at the top of the list's content that the floating bar covers.
pub fn inset<'a>(height: f32) -> Element<'a, Message> {
    space().height(height).into()
}

fn ease_out(t: f32) -> f32 {
    1.0 - (1.0 - t).powi(3)
}

#[cfg(test)]
mod tests {
    use super::*;

    const BAR: f32 = 64.0;

    fn scroll(bar: &mut CollapsingBar, offsets: &[f32], now: Instant) {
        for &offset in offsets {
            bar.scrolled(offset, BAR, now);
        }
    }

    #[test]
    fn scrolling_down_moves_the_bar_off_at_the_scroll_speed() {
        let now = Instant::now();
        let mut bar = CollapsingBar::default();
        scroll(&mut bar, &[10.0, 30.0], now);
        assert_eq!(bar.hidden(now), 30.0);
    }

    #[test]
    fn the_bar_never_hides_more_than_its_height() {
        let now = Instant::now();
        let mut bar = CollapsingBar::default();
        scroll(&mut bar, &[500.0], now);
        assert_eq!(bar.hidden(now), BAR);
    }

    #[test]
    fn the_bar_is_fully_shown_at_the_top_of_the_list() {
        let now = Instant::now();
        let mut bar = CollapsingBar::default();
        scroll(&mut bar, &[200.0, 0.0], now);
        assert_eq!(bar.hidden(now), 0.0);
        assert!(!bar.animating());
    }

    #[test]
    fn scrolling_back_up_slides_the_bar_in_from_mid_list() {
        let t0 = Instant::now();
        let mut bar = CollapsingBar::default();
        scroll(&mut bar, &[300.0, 400.0], t0);
        scroll(&mut bar, &[390.0], t0);
        assert!(bar.animating());

        let mid = t0 + REVEAL / 2;
        assert!(bar.hidden(mid) > 0.0 && bar.hidden(mid) < BAR);

        let done = t0 + REVEAL;
        bar.tick(done);
        assert_eq!(bar.hidden(done), 0.0);
        assert!(!bar.animating());
    }

    #[test]
    fn a_tiny_upward_jitter_does_not_bring_the_bar_back() {
        let now = Instant::now();
        let mut bar = CollapsingBar::default();
        scroll(&mut bar, &[300.0, 400.0, 398.0], now);
        assert!(!bar.animating());
        assert_eq!(bar.hidden(now), BAR);
    }

    #[test]
    fn scrolling_down_again_mid_slide_resumes_from_where_the_bar_is() {
        let t0 = Instant::now();
        let mut bar = CollapsingBar::default();
        scroll(&mut bar, &[300.0, 400.0, 380.0], t0);
        let mid = t0 + REVEAL / 2;
        let shown_at = bar.hidden(mid);

        bar.scrolled(390.0, BAR, mid);
        assert!(!bar.animating());
        assert_eq!(bar.hidden(mid), shown_at + 10.0);
    }
}

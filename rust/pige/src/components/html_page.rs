//! A page painted by an HTML engine (`pige_render`), shown as image tiles.
//!
//! The page is drawn at its CSS size, scaled down to fit when the pane is
//! narrower than the width it was laid out for. Pinch (or Ctrl+wheel) zooms
//! in; a page zoomed wider than the pane pans sideways with one finger or a
//! horizontal scroll. A tap or click that does not move becomes a
//! [`Message`] carrying the point in page coordinates; the reader resolves it
//! to a link off the UI thread. Known link boxes show a pointer cursor.

use std::sync::Arc;

use iced::advanced::image;
use iced::advanced::widget::{Tree, tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, renderer};
use iced::{Element, Event, Length, Point, Rectangle, Size, touch};

use crate::Message;

/// Rows per tile in device pixels; textures stay well under GPU limits.
const TILE_ROWS: u32 = 2048;
/// Movement, in logical points, beyond which a press is a drag, not a tap.
const TAP_SLOP: f32 = 8.0;

/// One horizontal strip of the page.
#[derive(Debug, Clone)]
pub struct Tile {
    pub handle: image::Handle,
    /// Top edge and height in CSS pixels.
    pub top: f32,
    pub height: f32,
}

/// A rendered page ready to draw.
#[derive(Debug)]
pub struct PageImage {
    pub id: pige_render::PageId,
    pub css_width: f32,
    pub css_height: f32,
    pub tiles: Vec<Tile>,
    pub links: Vec<pige_render::LinkArea>,
    pub truncated: bool,
}

impl PageImage {
    /// Split a rendered page into GPU-sized tiles.
    pub fn from_page(page: pige_render::RenderedPage) -> Self {
        let row_bytes = page.pixel_width as usize * 4;
        let scale = page.pixel_height as f32 / page.css_height.max(1) as f32;
        let mut tiles = Vec::new();
        let mut row = 0;
        while row < page.pixel_height {
            let rows = TILE_ROWS.min(page.pixel_height - row);
            let start = row as usize * row_bytes;
            let end = start + rows as usize * row_bytes;
            tiles.push(Tile {
                handle: image::Handle::from_rgba(
                    page.pixel_width,
                    rows,
                    page.rgba[start..end].to_vec(),
                ),
                top: row as f32 / scale,
                height: rows as f32 / scale,
            });
            row += rows;
        }
        Self {
            id: page.id,
            css_width: page.css_width as f32,
            css_height: page.css_height as f32,
            tiles,
            links: page.links,
            truncated: page.truncated,
        }
    }
}

pub struct HtmlPage<'a> {
    page: Arc<PageImage>,
    on_tap: Box<dyn Fn(pige_render::PageId, f32, f32) -> Message + 'a>,
}

pub fn html_page<'a>(
    page: Arc<PageImage>,
    on_tap: impl Fn(pige_render::PageId, f32, f32) -> Message + 'a,
) -> Element<'a, Message> {
    Element::new(HtmlPage {
        page,
        on_tap: Box::new(on_tap),
    })
}

/// Largest pinch zoom, in logical points per CSS pixel.
const MAX_ZOOM: f32 = 3.0;

/// Sideways fling, matching the reader's vertical one: below this speed
/// (points per second) a lift just stops; the speed keeps this share of
/// itself each second, and the fling ends under `FLING_STOP`.
const MIN_FLING_SPEED: f32 = 100.0;
const FLING_KEEP_PER_SECOND: f32 = 0.05;
const FLING_STOP: f32 = 20.0;

/// tan(10°): a drag whose sideways part stays under this share of its
/// vertical part counts as a plain vertical scroll.
const NEAR_VERTICAL: f32 = 0.176;

/// How long a tracked finger may stay silent before it is presumed lifted.
const STALE_FINGER: std::time::Duration = std::time::Duration::from_millis(1500);

/// The zoom a double tap toggles to, on top of fit-to-width.
const DOUBLE_TAP_ZOOM: f32 = 2.0;

/// Longest gap, and furthest distance, between the taps of a double tap.
const DOUBLE_TAP_WINDOW: std::time::Duration = std::time::Duration::from_millis(350);
const DOUBLE_TAP_SLOP: f32 = 40.0;

#[derive(Debug, Default)]
struct State {
    /// The page this zoom belongs to; a new page starts at fit-to-width.
    page: Option<pige_render::PageId>,
    pressed_at: Option<Point>,
    /// Fingers on the page, at their own reported window positions. The
    /// cursor cannot stand in for them: touch events arrive in batches that
    /// all share the last finger's cursor, so two fingers would look like one.
    /// Distances and sideways moves are the same in window and page terms
    /// (the reader only scrolls vertically).
    fingers: Vec<(touch::Finger, Point)>,
    /// When each tracked finger last reported, to drop one whose lift never
    /// arrived.
    finger_seen: Vec<(touch::Finger, std::time::Instant)>,
    /// Where the current one-finger drag started, and the axis it locked to.
    drag_origin: Option<Point>,
    /// Whether the finger has moved past [`TAP_SLOP`]: a drag, not a tap.
    dragging: bool,
    /// Whether this drag has left the near-vertical band and pans sideways
    /// too. Until then small sideways drift is ignored.
    free_pan: bool,
    /// Smoothed sideways finger speed (points per second) and when it last
    /// moved, for the fling after lifting.
    pan_velocity: f32,
    last_pan: Option<std::time::Instant>,
    /// A sideways fling in progress, with the last frame it advanced.
    fling: Option<Option<std::time::Instant>>,
    /// The last single tap, for double-tap zoom.
    last_tap: Option<(std::time::Instant, Point)>,
    pinch: Option<Pinch>,
    /// Zoom on top of fit-to-width; 1.0 shows the whole page width.
    user_zoom: f32,
    /// Horizontal scroll, in logical points, of a page zoomed wider than
    /// the pane.
    pan_x: f32,
    modifiers: iced::keyboard::Modifiers,
}

#[derive(Debug, Clone, Copy)]
struct Pinch {
    distance: f32,
    zoom: f32,
}

impl State {
    fn user_zoom(&self) -> f32 {
        if self.user_zoom > 0.0 {
            self.user_zoom
        } else {
            1.0
        }
    }

    fn finger(&mut self, id: touch::Finger, position: Point) {
        match self.fingers.iter_mut().find(|(finger, _)| *finger == id) {
            Some(entry) => entry.1 = position,
            None => self.fingers.push((id, position)),
        }
        let now = std::time::Instant::now();
        match self
            .finger_seen
            .iter_mut()
            .find(|(finger, _)| *finger == id)
        {
            Some(entry) => entry.1 = now,
            None => self.finger_seen.push((id, now)),
        }
    }

    fn forget_finger(&mut self, id: touch::Finger) {
        self.fingers.retain(|(finger, _)| *finger != id);
        self.finger_seen.retain(|(finger, _)| *finger != id);
    }

    /// Drop fingers that have not reported for a while. A finger on the
    /// glass keeps sending small moves; one that went silent was lifted
    /// without its lift reaching this page, and would otherwise turn the
    /// next one-finger drag into a pinch around a phantom point.
    fn forget_stale_fingers(&mut self) -> usize {
        let now = std::time::Instant::now();
        let stale: Vec<touch::Finger> = self
            .finger_seen
            .iter()
            .filter(|(_, seen)| now.duration_since(*seen) > STALE_FINGER)
            .map(|(finger, _)| *finger)
            .collect();
        for finger in &stale {
            self.forget_finger(*finger);
        }
        if !stale.is_empty() {
            self.pinch = None;
        }
        stale.len()
    }

    fn spread(&self) -> Option<(f32, Point)> {
        let [(_, a), (_, b), ..] = self.fingers.as_slice() else {
            return None;
        };
        Some((
            a.distance(*b),
            Point::new((a.x + b.x) / 2.0, (a.y + b.y) / 2.0),
        ))
    }
}

impl HtmlPage<'_> {
    /// Logical points per CSS pixel that fit the page to `available`.
    fn fit(&self, available: f32) -> f32 {
        (available / self.page.css_width.max(1.0)).min(1.0)
    }

    /// Logical points per CSS pixel with the user's zoom applied.
    fn zoom(&self, state: &State, available: f32) -> f32 {
        (self.fit(available) * state.user_zoom()).min(MAX_ZOOM.max(self.fit(available)))
    }

    fn max_pan(&self, state: &State, bounds: Rectangle) -> f32 {
        (self.page.css_width * self.zoom(state, bounds.width) - bounds.width).max(0.0)
    }

    fn page_point(&self, state: &State, bounds: Rectangle, point: Point) -> (f32, f32) {
        let zoom = self.zoom(state, bounds.width).max(f32::EPSILON);
        (
            (point.x - bounds.x + state.pan_x) / zoom,
            (point.y - bounds.y) / zoom,
        )
    }

    /// Zoom to `user_zoom`, keeping the page point under `anchor` in place
    /// horizontally (only `anchor.x` is used, so a window position will do).
    fn zoom_to(&self, state: &mut State, bounds: Rectangle, user_zoom: f32, anchor: Point) {
        let (page_x, _) = self.page_point(state, bounds, anchor);
        let fit = self.fit(bounds.width).max(f32::EPSILON);
        state.user_zoom = user_zoom.clamp(1.0, (MAX_ZOOM / fit).max(1.0));
        let zoom = self.zoom(state, bounds.width);
        state.pan_x =
            (page_x * zoom - (anchor.x - bounds.x)).clamp(0.0, self.max_pan(state, bounds));
    }
}

impl<Theme, Renderer> Widget<Message, Theme, Renderer> for HtmlPage<'_>
where
    Renderer: image::Renderer<Handle = image::Handle>,
{
    fn size(&self) -> Size<Length> {
        Size::new(Length::Fill, Length::Shrink)
    }

    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        _renderer: &Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        let state = tree.state.downcast_mut::<State>();
        if state.page != Some(self.page.id) {
            *state = State {
                page: Some(self.page.id),
                modifiers: state.modifiers,
                ..State::default()
            };
        }
        let available = limits.max().width.max(1.0);
        let zoom = self.zoom(state, available);
        let width = available.min(self.page.css_width * zoom).max(1.0);
        layout::Node::new(Size::new(width, self.page.css_height * zoom))
    }

    fn draw(
        &self,
        tree: &Tree,
        renderer: &mut Renderer,
        _theme: &Theme,
        _style: &renderer::Style,
        layout: Layout<'_>,
        _cursor: mouse::Cursor,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_ref::<State>();
        let bounds = layout.bounds();
        let zoom = self.zoom(state, bounds.width);
        let Some(clip) = bounds.intersection(viewport) else {
            return;
        };
        renderer.with_layer(clip, |renderer| {
            for tile in &self.page.tiles {
                let rect = Rectangle {
                    x: bounds.x - state.pan_x,
                    y: bounds.y + tile.top * zoom,
                    width: self.page.css_width * zoom,
                    height: tile.height * zoom,
                };
                if rect.intersection(&clip).is_none() {
                    continue;
                }
                renderer.draw_image(
                    image::Image {
                        handle: tile.handle.clone(),
                        filter_method: image::FilterMethod::Linear,
                        rotation: iced::Radians(0.0),
                        border_radius: Default::default(),
                        opacity: 1.0,
                        snap: true,
                    },
                    rect,
                    clip,
                );
            }
        });
    }

    fn update(
        &mut self,
        tree: &mut Tree,
        event: &Event,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _renderer: &Renderer,
        _clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        _viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<State>();
        let bounds = layout.bounds();
        match event {
            Event::Window(iced::window::Event::RedrawRequested(now)) => {
                let Some(last_frame) = state.fling else {
                    return;
                };
                let seconds = last_frame.map_or(0.0, |last| now.duration_since(last).as_secs_f32());
                let max = self.max_pan(state, bounds);
                let before = state.pan_x;
                state.pan_x = (state.pan_x - state.pan_velocity * seconds).clamp(0.0, max);
                state.pan_velocity *= FLING_KEEP_PER_SECOND.powf(seconds);
                let at_edge = seconds > 0.0 && state.pan_x == before;
                if at_edge || state.pan_velocity.abs() < FLING_STOP {
                    state.fling = None;
                    state.pan_velocity = 0.0;
                } else {
                    state.fling = Some(Some(*now));
                    shell.request_redraw();
                }
            }
            Event::Keyboard(iced::keyboard::Event::ModifiersChanged(modifiers)) => {
                state.modifiers = *modifiers;
            }
            Event::Mouse(mouse::Event::WheelScrolled { delta }) => {
                let Some(point) = cursor.position_over(bounds) else {
                    return;
                };
                let (x, y) = match *delta {
                    mouse::ScrollDelta::Lines { x, y } => (x * 40.0, y * 40.0),
                    mouse::ScrollDelta::Pixels { x, y } => (x, y),
                };
                if state.modifiers.command() {
                    let zoom = state.user_zoom() * (1.0 + y / 400.0).clamp(0.5, 2.0);
                    self.zoom_to(state, bounds, zoom, point);
                    shell.invalidate_layout();
                    shell.request_redraw();
                    shell.capture_event();
                } else if x != 0.0 && self.max_pan(state, bounds) > 0.0 {
                    state.pan_x = (state.pan_x - x).clamp(0.0, self.max_pan(state, bounds));
                    shell.request_redraw();
                    shell.capture_event();
                }
            }
            Event::Mouse(mouse::Event::ButtonPressed(mouse::Button::Left)) => {
                state.pressed_at = cursor.position_over(bounds);
            }
            Event::Mouse(mouse::Event::ButtonReleased(mouse::Button::Left)) => {
                let start = state.pressed_at.take();
                if let (Some(start), Some(end)) = (start, cursor.position_over(bounds))
                    && start.distance(end) <= TAP_SLOP
                {
                    let (x, y) = self.page_point(state, bounds, end);
                    shell.publish((self.on_tap)(self.page.id, x, y));
                }
            }
            Event::Touch(touch::Event::FingerPressed { id, position }) => {
                // A first finger must land on the page; a second one joins it
                // wherever it lands.
                let stale = state.forget_stale_fingers();
                if state.fingers.is_empty() && cursor.position_over(bounds).is_none() {
                    return;
                }
                state.finger(*id, *position);
                log::info!(
                    "html page: finger {id:?} down, {} on page{}",
                    state.fingers.len(),
                    if stale > 0 {
                        format!(" ({stale} stale dropped)")
                    } else {
                        String::new()
                    }
                );
                if state.fingers.len() >= 2 {
                    // A second finger starts a pinch, never a tap.
                    state.pressed_at = None;
                    state.pinch = state.spread().map(|(distance, _)| Pinch {
                        distance: distance.max(1.0),
                        zoom: state.user_zoom(),
                    });
                    log::info!("html page: pinch started at zoom {:.2}", state.user_zoom());
                    shell.capture_event();
                } else {
                    state.pressed_at = Some(*position);
                    // A finger on a moving page stops it, as on phones.
                    state.fling = None;
                    state.pan_velocity = 0.0;
                    state.last_pan = None;
                    state.drag_origin = Some(*position);
                    state.dragging = false;
                    state.free_pan = false;
                }
            }
            Event::Touch(touch::Event::FingerMoved { id, position }) => {
                let Some(previous) = state
                    .fingers
                    .iter()
                    .find(|(finger, _)| finger == id)
                    .map(|(_, point)| *point)
                else {
                    // A finger that landed while the reader was flinging: the
                    // scroller kept that press to stop the fling, so this page
                    // first hears of the finger now. Take it up as a fresh
                    // drag, so it can still pan sideways or lock to an axis.
                    if state.fingers.is_empty() && cursor.position_over(bounds).is_some() {
                        state.finger(*id, *position);
                        state.pressed_at = None;
                        state.fling = None;
                        state.pan_velocity = 0.0;
                        state.last_pan = None;
                        state.drag_origin = Some(*position);
                        state.dragging = false;
                        state.free_pan = false;
                        log::info!("html page: finger {id:?} joined mid-drag");
                    }
                    return;
                };
                state.finger(*id, *position);
                if let (Some(pinch), Some((distance, centre))) = (state.pinch, state.spread()) {
                    let zoom = pinch.zoom * distance / pinch.distance;
                    self.zoom_to(state, bounds, zoom, centre);
                    shell.invalidate_layout();
                    shell.request_redraw();
                    shell.capture_event();
                } else if self.max_pan(state, bounds) > 0.0 {
                    // One finger on a zoomed page moves it both ways at once:
                    // this page pans sideways while the reader's scroller,
                    // which also sees the move, scrolls vertically. The event
                    // is left uncaptured for that.
                    if !state.dragging
                        && let Some(origin) = state.drag_origin
                    {
                        let moved = *position - origin;
                        state.dragging = moved.x.hypot(moved.y) > TAP_SLOP;
                    }
                    if state.dragging
                        && !state.free_pan
                        && let Some(origin) = state.drag_origin
                    {
                        // A drag within ~10° of vertical is a scroll: its
                        // sideways drift is ignored. Once it leaves that band
                        // it pans freely for the rest of the drag.
                        let moved = *position - origin;
                        state.free_pan = moved.x.abs() > moved.y.abs() * NEAR_VERTICAL;
                    }
                    if state.dragging && state.free_pan {
                        let dx = position.x - previous.x;
                        state.pan_x = (state.pan_x - dx).clamp(0.0, self.max_pan(state, bounds));
                        let now = std::time::Instant::now();
                        if let Some(last) = state.last_pan {
                            let seconds = now.duration_since(last).as_secs_f32().max(0.001);
                            state.pan_velocity = state.pan_velocity * 0.2 + dx * (0.8 / seconds);
                        }
                        state.last_pan = Some(now);
                        shell.request_redraw();
                    }
                }
            }
            Event::Touch(touch::Event::FingerLifted { id, position }) => {
                if !state.fingers.iter().any(|(finger, _)| finger == id) {
                    return;
                }
                let was_pinch = state.pinch.is_some();
                state.forget_finger(*id);
                log::info!(
                    "html page: finger {id:?} up, {} left, pan {:.0}/{:.0} zoom {:.2}",
                    state.fingers.len(),
                    state.pan_x,
                    self.max_pan(state, bounds),
                    self.zoom(state, bounds.width),
                );
                if state.fingers.len() < 2 && state.pinch.take().is_some() {
                    log::info!("html page: pinch ended at zoom {:.2}", state.user_zoom());
                }
                let start = state.pressed_at.take();
                let panned = std::mem::take(&mut state.dragging);
                state.drag_origin = None;
                if panned
                    && state.fingers.is_empty()
                    && state
                        .last_pan
                        .is_some_and(|last| last.elapsed() < std::time::Duration::from_millis(50))
                    && state.pan_velocity.abs() >= MIN_FLING_SPEED
                {
                    state.fling = Some(None);
                    shell.request_redraw();
                }
                if panned {
                    // Not a tap. Left uncaptured so the reader starts its
                    // vertical fling too: a diagonal swipe flings diagonally.
                    return;
                }
                if was_pinch {
                    shell.capture_event();
                    return;
                }
                let Some(start) = start else {
                    return;
                };
                if start.distance(*position) > TAP_SLOP {
                    return;
                }
                let now = std::time::Instant::now();
                let double = state.last_tap.take().is_some_and(|(at, point)| {
                    now.duration_since(at) <= DOUBLE_TAP_WINDOW
                        && point.distance(*position) <= DOUBLE_TAP_SLOP
                });
                if double {
                    let target = if state.user_zoom() > 1.05 {
                        1.0
                    } else {
                        DOUBLE_TAP_ZOOM
                    };
                    self.zoom_to(state, bounds, target, *position);
                    shell.invalidate_layout();
                    shell.request_redraw();
                    shell.capture_event();
                    return;
                }
                state.last_tap = Some((now, *position));
                // Links are hit-tested in page coordinates, which need the
                // scrolled (cursor) position rather than the window one.
                let local = cursor.position().unwrap_or(*position);
                if bounds.contains(local) {
                    let (x, y) = self.page_point(state, bounds, local);
                    shell.publish((self.on_tap)(self.page.id, x, y));
                }
            }
            Event::Touch(touch::Event::FingerLost { id, .. }) => {
                log::info!("html page: finger {id:?} lost");
                state.forget_finger(*id);
                state.pinch = None;
                state.pressed_at = None;
            }
            _ => {}
        }
    }

    fn mouse_interaction(
        &self,
        tree: &Tree,
        layout: Layout<'_>,
        cursor: mouse::Cursor,
        _viewport: &Rectangle,
        _renderer: &Renderer,
    ) -> mouse::Interaction {
        let state = tree.state.downcast_ref::<State>();
        let bounds = layout.bounds();
        let Some(point) = cursor.position_over(bounds) else {
            return mouse::Interaction::None;
        };
        let (x, y) = self.page_point(state, bounds, point);
        if self.page.links.iter().any(|link| link.contains(x, y)) {
            mouse::Interaction::Pointer
        } else {
            mouse::Interaction::None
        }
    }
}

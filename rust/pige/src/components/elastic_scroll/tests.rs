use std::time::Instant;

use iced::advanced::widget::Tree;
use iced::advanced::{Layout, Shell, layout, mouse};
use iced::{Element, Event, Point, Rectangle, Size, touch, window};

use super::*;
use crate::Message;
use iced::Fill;
use iced::advanced::renderer::Headless;
use iced::widget::{column, container, scrollable};

fn new_spring() -> Spring {
    Spring::default()
}

#[test]
fn resistance_grows_but_stays_within_the_limit() {
    let limit = 12.0;
    let near = resistance(4.0, limit);
    let far = resistance(100.0, limit);
    assert!(near > 0.0 && near < 4.0);
    assert!(far > near);
    assert!(far < limit);
    assert_eq!(resistance(f32::NAN, limit), 0.0);
    assert_eq!(resistance(10.0, 0.0), 0.0);
    assert_eq!(resistance(-4.0, limit), -near);
}

#[test]
fn consumed_scroll_movement_leaves_no_outward_residual() {
    // Translation grows as content scrolls down, so scrolling consumes a
    // finger delta of the opposite sign.
    assert_eq!(outward_delta(End::Top, 10.0, -10.0), 0.0);
    assert_eq!(outward_delta(End::Bottom, -10.0, 10.0), 0.0);
    // At a clamped edge nothing is consumed and the whole pull remains.
    assert_eq!(outward_delta(End::Top, 10.0, 0.0), 10.0);
    assert_eq!(outward_delta(End::Bottom, -10.0, 0.0), -10.0);
}

#[test]
fn displacement_limit_uses_the_smaller_cap() {
    assert_eq!(displacement_limit(1000.0), MAX_DISPLACEMENT);
    assert_eq!(displacement_limit(400.0), 40.0);
    assert_eq!(displacement_limit(200.0), 20.0);
    assert_eq!(displacement_limit(0.0), 0.0);
    assert_eq!(displacement_limit(f32::NAN), 0.0);
}

#[test]
fn a_firm_pull_reaches_most_of_the_cap() {
    let limit = displacement_limit(400.0);
    assert!(resistance(220.0, limit) > limit * 0.8);
    assert!(resistance(220.0, limit) < limit);
}

#[test]
fn released_spring_settles_exactly_to_zero() {
    let mut settled = new_spring();
    settled.pull(80.0, 20.0);
    assert!(settled.position() > 0.0);
    let mut moving = true;
    for _ in 0..200 {
        moving = settled.tick(1.0 / 60.0);
        if !moving {
            break;
        }
    }
    assert!(!moving);
    assert_eq!(settled.position(), 0.0);
    assert!(!settled.tick(0.016));
}

#[test]
fn spring_tick_is_bounded_and_finite() {
    let mut long = new_spring();
    long.pull(80.0, 32.0);
    assert!(long.tick(10.0));
    assert!(long.position().is_finite());
    let mut nan = new_spring();
    nan.pull(80.0, 32.0);
    assert!(nan.tick(f32::NAN));
    assert!(nan.position().is_finite());
}

#[test]
fn interruption_reuses_the_current_position() {
    let limit = 32.0;
    let mut spring = Spring::default();
    spring.pull(60.0, limit);
    let position = spring.position();
    let raw = spring.interrupt(limit);
    assert!((resistance(raw, limit) - position).abs() < 0.001);
}

#[test]
fn row_spread_is_zero_at_the_touched_edge_and_bounded_away_from_it() {
    let viewport = Rectangle {
        x: 0.0,
        y: 100.0,
        width: 300.0,
        height: 400.0,
    };
    let top = Rectangle {
        x: 0.0,
        y: 100.0,
        width: 300.0,
        height: 48.0,
    };
    let middle = Rectangle {
        x: 0.0,
        y: 300.0,
        width: 300.0,
        height: 48.0,
    };
    let bottom = Rectangle {
        x: 0.0,
        y: 452.0,
        width: 300.0,
        height: 48.0,
    };
    let values = Values {
        total: 20.0,
        edge: Edge::Top,
    };
    assert_eq!(row_offset(values, top, viewport), 0.0);
    assert!(row_offset(values, middle, viewport) > 1.0);
    assert!(row_offset(values, bottom, viewport) > row_offset(values, middle, viewport));
    assert!(row_offset(values, bottom, viewport) <= 6.0);

    let values = Values {
        total: -20.0,
        edge: Edge::Bottom,
    };
    assert!(row_offset(values, top, viewport) < row_offset(values, middle, viewport));
    assert!(row_offset(values, top, viewport) < -1.0);
    assert_eq!(row_offset(values, bottom, viewport), 0.0);
}

thread_local! {
    static RENDERER: std::cell::OnceCell<&'static iced::Renderer> =
        const { std::cell::OnceCell::new() };
}

/// One adapter per test thread. Creating a headless renderer per event used
/// to take ~130 ms, which made every synthetic flick look stationary to the
/// scrollable and to velocity tracking. The renderer is leaked so its wgpu
/// teardown cannot run during thread-local destruction.
fn with_renderer<T>(f: impl FnOnce(&iced::Renderer) -> T) -> T {
    RENDERER.with(|cell| {
        let renderer = *cell.get_or_init(|| {
            Box::leak(Box::new(
                futures::executor::block_on(<iced::Renderer as Headless>::new(
                    iced::Font::DEFAULT,
                    16.0.into(),
                    None,
                ))
                .expect("headless wgpu adapter"),
            ))
        });
        f(renderer)
    })
}

fn list_content() -> Element<'static, Message> {
    let mut rows = column![];
    for index in 0..30 {
        rows = rows.push(container(iced::widget::text(format!("{index}"))).height(48.0));
    }
    rows.into()
}

fn list() -> Element<'static, Message> {
    scrollable(list_content())
        .id("test-scroll")
        .width(Fill)
        .height(Fill)
        .into()
}

fn harness(policy: Policy) -> (Element<'static, Message>, Tree, layout::Node, Motion) {
    harness_with(policy, true)
}

/// `retained` builds the wrapper even while the feature switch is off, so
/// the implementation keeps its coverage; `false` goes through the same
/// production entry point the launcher uses.
fn harness_with(
    policy: Policy,
    retained: bool,
) -> (Element<'static, Message>, Tree, layout::Node, Motion) {
    let motion = Motion::new();
    let scroller: Element<'static, Message> = scrollable(content(list_content(), &motion))
        .id("test-scroll")
        .width(Fill)
        .height(Fill)
        .into();
    let mut element = if retained {
        wrap_unconditional(scroller, motion.clone(), policy)
    } else {
        wrap(scroller, motion.clone(), policy)
    };
    let mut tree = Tree::new(&element);
    let node = with_renderer(|renderer| {
        element.as_widget_mut().layout(
            &mut tree,
            renderer,
            &layout::Limits::new(Size::ZERO, Size::new(300.0, 200.0)),
        )
    });
    (element, tree, node, motion)
}

#[test]
#[ignore = "requires a headless wgpu adapter; run explicitly with --ignored"]
fn the_production_entry_point_enables_the_elastic_wrapper() {
    let (mut element, mut tree, node, motion) = harness_with(Policy::Normal, false);
    let mut scroll = iced::advanced::widget::operation::scrollable::scroll_to::<()>(
        iced::widget::Id::new("test-scroll"),
        iced::widget::scrollable::AbsoluteOffset {
            x: 0.0,
            y: 100_000.0,
        }
        .into(),
    );
    with_renderer(|renderer| {
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), renderer, &mut scroll);
    });
    drag(
        &mut element,
        &mut tree,
        &node,
        Point::new(150.0, 150.0),
        Point::new(150.0, 70.0),
    );
    assert!(motion.values().total < 0.0, "{:?}", motion.values());
    assert_eq!(motion.values().edge, Edge::Bottom);
}

fn event(
    element: &mut Element<'static, Message>,
    tree: &mut Tree,
    node: &layout::Node,
    event: Event,
    messages: &mut Vec<Message>,
) {
    send(element, tree, node, event, messages, false);
}

fn send(
    element: &mut Element<'static, Message>,
    tree: &mut Tree,
    node: &layout::Node,
    event: Event,
    messages: &mut Vec<Message>,
    watch_redraw: bool,
) -> window::RedrawRequest {
    let mut shell = Shell::new(messages);
    // Iced maps a live finger to a cursor position; without it the
    // scrollable cannot consume touch movement.
    let cursor = match &event {
        Event::Touch(
            touch::Event::FingerPressed { position, .. }
            | touch::Event::FingerMoved { position, .. }
            | touch::Event::FingerLifted { position, .. },
        ) => mouse::Cursor::Available(*position),
        _ => mouse::Cursor::Unavailable,
    };
    with_renderer(|renderer| {
        element.as_widget_mut().update(
            tree,
            &event,
            Layout::new(node),
            cursor,
            renderer,
            &mut iced::advanced::clipboard::Null,
            &mut shell,
            &Rectangle::with_size(Size::new(300.0, 200.0)),
        );
    });
    if watch_redraw {
        shell.redraw_request()
    } else {
        window::RedrawRequest::Wait
    }
}

fn drag(
    element: &mut Element<'static, Message>,
    tree: &mut Tree,
    node: &layout::Node,
    from: Point,
    to: Point,
) {
    let mut messages = Vec::new();
    event(
        element,
        tree,
        node,
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: from,
        }),
        &mut messages,
    );
    let steps = 8;
    for step in 1..=steps {
        let t = step as f32 / steps as f32;
        let position = Point::new(from.x + (to.x - from.x) * t, from.y + (to.y - from.y) * t);
        event(
            element,
            tree,
            node,
            Event::Touch(touch::Event::FingerMoved {
                id: touch::Finger(1),
                position,
            }),
            &mut messages,
        );
    }
    event(
        element,
        tree,
        node,
        Event::Touch(touch::Event::FingerLifted {
            id: touch::Finger(1),
            position: to,
        }),
        &mut messages,
    );
}

fn scrolled_to_bottom(policy: Policy) -> (Element<'static, Message>, Tree, layout::Node, Motion) {
    let (mut element, mut tree, node, motion) = harness(policy);
    let mut messages = Vec::new();
    let mut scroll = iced::advanced::widget::operation::scrollable::scroll_to::<()>(
        iced::widget::Id::new("test-scroll"),
        iced::widget::scrollable::AbsoluteOffset {
            x: 0.0,
            y: 100_000.0,
        }
        .into(),
    );
    with_renderer(|renderer| {
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), renderer, &mut scroll);
    });
    event(
        &mut element,
        &mut tree,
        &node,
        Event::Window(window::Event::RedrawRequested(Instant::now())),
        &mut messages,
    );
    assert_eq!(motion.values().total, 0.0);
    (element, tree, node, motion)
}

#[test]
#[ignore = "requires a headless wgpu adapter; run explicitly with --ignored"]
fn outward_drag_at_the_bottom_bounces_but_inward_does_not() {
    let (mut element, mut tree, node, motion) = scrolled_to_bottom(Policy::Normal);
    drag(
        &mut element,
        &mut tree,
        &node,
        Point::new(150.0, 150.0),
        Point::new(150.0, 70.0),
    );
    assert!(motion.values().total < 0.0, "{:?}", motion.values());
    assert_eq!(motion.values().edge, Edge::Bottom);

    // Dragging back down scrolls the list away from the bottom: it may
    // stretch with its speed, but never as a bottom overscroll, and it
    // must return to rest.
    let (mut element, mut tree, node, motion) = scrolled_to_bottom(Policy::Normal);
    let mut messages = Vec::new();
    drag(
        &mut element,
        &mut tree,
        &node,
        Point::new(150.0, 70.0),
        Point::new(150.0, 150.0),
    );
    assert!(
        motion.values().total >= 0.0,
        "inward scrolling must not push past the bottom: {:?}",
        motion.values()
    );
    let start = Instant::now();
    for frame in 1..=240 {
        event(
            &mut element,
            &mut tree,
            &node,
            Event::Window(window::Event::RedrawRequested(
                start + std::time::Duration::from_millis(16 * frame),
            )),
            &mut messages,
        );
        if motion.values().total == 0.0 {
            break;
        }
    }
    assert_eq!(motion.values().total, 0.0);
}

#[test]
#[ignore = "requires a headless wgpu adapter; run explicitly with --ignored"]
fn a_fling_that_reaches_the_bottom_stretches_then_settles() {
    let (mut element, mut tree, node, motion) = harness(Policy::Normal);
    let mut messages = Vec::new();
    event(
        &mut element,
        &mut tree,
        &node,
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: Point::new(150.0, 180.0),
        }),
        &mut messages,
    );
    for y in [160.0, 140.0, 120.0, 100.0, 80.0] {
        event(
            &mut element,
            &mut tree,
            &node,
            Event::Touch(touch::Event::FingerMoved {
                id: touch::Finger(1),
                position: Point::new(150.0, y),
            }),
            &mut messages,
        );
    }
    event(
        &mut element,
        &mut tree,
        &node,
        Event::Touch(touch::Event::FingerLifted {
            id: touch::Finger(1),
            position: Point::new(150.0, 80.0),
        }),
        &mut messages,
    );
    let start = Instant::now();
    let mut peak = 0.0_f32;
    for frame in 1..=180 {
        event(
            &mut element,
            &mut tree,
            &node,
            Event::Window(window::Event::RedrawRequested(
                start + std::time::Duration::from_millis(16 * frame),
            )),
            &mut messages,
        );
        peak = peak.min(motion.values().total);
    }
    assert!(peak < -3.0, "fling must stretch the bottom: {peak}");
    assert_eq!(motion.values().total, 0.0);
}

#[test]
#[ignore = "requires a headless wgpu adapter; run explicitly with --ignored"]
fn a_single_locking_move_past_the_edge_still_bounces() {
    // A quick flick often arrives as one large move; it must not be
    // discarded just because it also decides the gesture axis.
    let (mut element, mut tree, node, motion) = harness(Policy::Normal);
    let mut messages = Vec::new();
    event(
        &mut element,
        &mut tree,
        &node,
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: Point::new(150.0, 60.0),
        }),
        &mut messages,
    );
    event(
        &mut element,
        &mut tree,
        &node,
        Event::Touch(touch::Event::FingerMoved {
            id: touch::Finger(1),
            position: Point::new(150.0, 160.0),
        }),
        &mut messages,
    );
    assert!(motion.values().total > 5.0, "{:?}", motion.values());
    assert_eq!(motion.values().edge, Edge::Top);
}

#[test]
#[ignore = "requires a headless wgpu adapter; run explicitly with --ignored"]
fn outward_drag_at_the_top_bounces_and_launcher_policy_skips_it() {
    let (mut element, mut tree, node, motion) = harness(Policy::Normal);
    drag(
        &mut element,
        &mut tree,
        &node,
        Point::new(150.0, 60.0),
        Point::new(150.0, 160.0),
    );
    assert!(motion.values().total > 0.0, "{:?}", motion.values());
    assert_eq!(motion.values().edge, Edge::Top);

    let (mut element, mut tree, node, motion) = harness(Policy::LauncherTop);
    drag(
        &mut element,
        &mut tree,
        &node,
        Point::new(150.0, 60.0),
        Point::new(150.0, 160.0),
    );
    assert_eq!(motion.values().total, 0.0);
    assert_eq!(motion.values().edge, Edge::None);
}

#[test]
#[ignore = "requires a headless wgpu adapter; run explicitly with --ignored"]
fn horizontal_drag_second_finger_and_outside_touch_do_not_bounce() {
    let (mut element, mut tree, node, motion) = harness(Policy::Normal);
    let mut messages = Vec::new();
    drag(
        &mut element,
        &mut tree,
        &node,
        Point::new(30.0, 100.0),
        Point::new(200.0, 108.0),
    );
    assert_eq!(motion.values().total, 0.0);

    event(
        &mut element,
        &mut tree,
        &node,
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: Point::new(150.0, 150.0),
        }),
        &mut messages,
    );
    event(
        &mut element,
        &mut tree,
        &node,
        Event::Touch(touch::Event::FingerMoved {
            id: touch::Finger(1),
            position: Point::new(150.0, 90.0),
        }),
        &mut messages,
    );
    let first = motion.values();
    event(
        &mut element,
        &mut tree,
        &node,
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(2),
            position: Point::new(150.0, 150.0),
        }),
        &mut messages,
    );
    event(
        &mut element,
        &mut tree,
        &node,
        Event::Touch(touch::Event::FingerMoved {
            id: touch::Finger(2),
            position: Point::new(150.0, 20.0),
        }),
        &mut messages,
    );
    assert_eq!(motion.values(), first);

    let (mut element, mut tree, node, motion) = harness(Policy::Normal);
    drag(
        &mut element,
        &mut tree,
        &node,
        Point::new(150.0, 300.0),
        Point::new(150.0, 200.0),
    );
    assert_eq!(motion.values().total, 0.0);
}

#[test]
#[ignore = "requires a headless wgpu adapter; run explicitly with --ignored"]
fn released_bounce_settles_on_redraw_and_layout_does_not_change() {
    let (mut element, mut tree, node, motion) = harness(Policy::Normal);
    let height = node.size().height;
    drag(
        &mut element,
        &mut tree,
        &node,
        Point::new(150.0, 60.0),
        Point::new(150.0, 160.0),
    );
    assert!(motion.values().total > 0.0);
    let start = Instant::now();
    let mut messages = Vec::new();
    let mut last = motion.values().total;
    for frame in 1..=200 {
        event(
            &mut element,
            &mut tree,
            &node,
            Event::Window(window::Event::RedrawRequested(
                start + std::time::Duration::from_millis(16 * frame),
            )),
            &mut messages,
        );
        let now = motion.values().total;
        assert!(
            now.abs() <= last.abs() + 0.001,
            "must not grow after release"
        );
        last = now;
        if now == 0.0 {
            break;
        }
    }
    assert_eq!(motion.values().total, 0.0);
    let relaid = with_renderer(|renderer| {
        element.as_widget_mut().layout(
            &mut tree,
            renderer,
            &layout::Limits::new(Size::ZERO, Size::new(300.0, 200.0)),
        )
    });
    assert_eq!(relaid.size().height, height);
    assert_eq!(relaid.size().width, 300.0);
}

#[test]
#[ignore = "requires a headless wgpu adapter; run explicitly with --ignored"]
fn scrolling_in_the_middle_stretches_with_speed_and_settles() {
    let (mut element, mut tree, node, motion) = harness(Policy::Normal);
    let mut messages = Vec::new();
    event(
        &mut element,
        &mut tree,
        &node,
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: Point::new(150.0, 150.0),
        }),
        &mut messages,
    );
    for y in [140.0, 130.0, 120.0, 110.0, 100.0] {
        event(
            &mut element,
            &mut tree,
            &node,
            Event::Touch(touch::Event::FingerMoved {
                id: touch::Finger(1),
                position: Point::new(150.0, y),
            }),
            &mut messages,
        );
    }
    assert!(
        motion.values().total.abs() > 0.5,
        "a moving list should stretch away from the edges: {:?}",
        motion.values()
    );
    event(
        &mut element,
        &mut tree,
        &node,
        Event::Touch(touch::Event::FingerLifted {
            id: touch::Finger(1),
            position: Point::new(150.0, 100.0),
        }),
        &mut messages,
    );
    let start = Instant::now();
    for frame in 1..=240 {
        event(
            &mut element,
            &mut tree,
            &node,
            Event::Window(window::Event::RedrawRequested(
                start + std::time::Duration::from_millis(16 * frame),
            )),
            &mut messages,
        );
        if motion.values().total == 0.0 {
            break;
        }
    }
    assert_eq!(motion.values().total, 0.0);
}

#[test]
#[ignore = "requires a headless wgpu adapter; run explicitly with --ignored"]
fn a_stationary_tap_does_not_bounce_and_settling_stops_requesting_frames() {
    let (mut element, mut tree, node, motion) = harness(Policy::Normal);
    let mut messages = Vec::new();
    event(
        &mut element,
        &mut tree,
        &node,
        Event::Touch(touch::Event::FingerPressed {
            id: touch::Finger(1),
            position: Point::new(150.0, 100.0),
        }),
        &mut messages,
    );
    event(
        &mut element,
        &mut tree,
        &node,
        Event::Touch(touch::Event::FingerLifted {
            id: touch::Finger(1),
            position: Point::new(150.0, 100.0),
        }),
        &mut messages,
    );
    assert_eq!(motion.values().total, 0.0);

    drag(
        &mut element,
        &mut tree,
        &node,
        Point::new(150.0, 60.0),
        Point::new(150.0, 160.0),
    );
    let start = Instant::now();
    let mut frame = 0;
    loop {
        frame += 1;
        let request = send(
            &mut element,
            &mut tree,
            &node,
            Event::Window(window::Event::RedrawRequested(
                start + std::time::Duration::from_millis(16 * frame),
            )),
            &mut messages,
            true,
        );
        if motion.values().total == 0.0 {
            assert_eq!(request, window::RedrawRequest::Wait);
            break;
        }
        assert_ne!(request, window::RedrawRequest::Wait);
        assert!(frame < 200);
    }
    assert!(frame < 200);
}

#[test]
#[ignore = "requires a headless wgpu adapter; run explicitly with --ignored"]
fn programmatic_scroll_clears_a_stale_bounce() {
    let (mut element, mut tree, node, motion) = harness(Policy::Normal);
    drag(
        &mut element,
        &mut tree,
        &node,
        Point::new(150.0, 60.0),
        Point::new(150.0, 160.0),
    );
    assert!(motion.values().total > 0.0);
    let mut scroll = iced::advanced::widget::operation::scrollable::scroll_to::<()>(
        iced::widget::Id::new("test-scroll"),
        iced::widget::scrollable::AbsoluteOffset { x: 0.0, y: 40.0 }.into(),
    );
    with_renderer(|renderer| {
        element
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), renderer, &mut scroll);
    });
    assert_eq!(motion.values().total, 0.0);
}

#[test]
#[ignore = "requires a headless wgpu adapter; run explicitly with --ignored"]
fn resize_clears_a_stale_bounce() {
    let (mut element, mut tree, node, motion) = harness(Policy::Normal);
    drag(
        &mut element,
        &mut tree,
        &node,
        Point::new(150.0, 60.0),
        Point::new(150.0, 160.0),
    );
    assert!(motion.values().total > 0.0);
    with_renderer(|renderer| {
        element.as_widget_mut().layout(
            &mut tree,
            renderer,
            &layout::Limits::new(Size::ZERO, Size::new(300.0, 300.0)),
        );
    });
    assert_eq!(motion.values().total, 0.0);
}

#[test]
#[ignore = "requires a headless wgpu adapter; run explicitly with --ignored"]
fn content_ignores_presses_while_displaced_but_forwards_scroll_operations() {
    use iced::advanced::widget::operation::scrollable::{scroll_by, scroll_to};
    let motion = Motion::new();
    motion.set(10.0, Edge::Top);
    let mut content = content(list(), &motion);
    let mut tree = Tree::new(&content);
    let node = with_renderer(|renderer| {
        content.as_widget_mut().layout(
            &mut tree,
            renderer,
            &layout::Limits::new(Size::ZERO, Size::new(300.0, 200.0)),
        )
    });
    let mut messages = Vec::new();
    with_renderer(|renderer| {
        content.as_widget_mut().update(
            &mut tree,
            &Event::Touch(touch::Event::FingerPressed {
                id: touch::Finger(1),
                position: Point::new(150.0, 100.0),
            }),
            Layout::new(&node),
            mouse::Cursor::Available(Point::new(150.0, 100.0)),
            renderer,
            &mut iced::advanced::clipboard::Null,
            &mut Shell::new(&mut messages),
            &Rectangle::with_size(Size::new(300.0, 200.0)),
        );
    });
    assert!(messages.is_empty());

    let mut offset = scroll_to::<()>(
        iced::widget::Id::new("test-scroll"),
        iced::widget::scrollable::AbsoluteOffset { x: 0.0, y: 40.0 }.into(),
    );
    let mut by = scroll_by::<()>(
        iced::widget::Id::new("test-scroll"),
        iced::widget::scrollable::AbsoluteOffset { x: 0.0, y: 10.0 },
    );
    with_renderer(|renderer| {
        content
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), renderer, &mut offset);
        content
            .as_widget_mut()
            .operate(&mut tree, Layout::new(&node), renderer, &mut by);
    });
}

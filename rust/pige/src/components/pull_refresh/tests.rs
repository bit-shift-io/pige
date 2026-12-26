use super::*;

#[test]
fn resistance_is_bounded_and_monotonic() {
    let limit = 96.0;
    assert_eq!(resistance(0.0, limit), 0.0);
    assert_eq!(resistance(-20.0, limit), 0.0);
    assert_eq!(resistance(f32::NAN, limit), 0.0);
    let small = resistance(40.0, limit);
    let large = resistance(400.0, limit);
    assert!(small > 0.0 && small < large);
    assert!(large < limit);
}

#[test]
fn a_pull_triggers_only_past_the_threshold() {
    assert!(!triggers(63.9, 64.0));
    assert!(triggers(64.0, 64.0));
    assert!(triggers(80.0, 64.0));
    assert!(!triggers(f32::NAN, 64.0));
}

#[test]
fn progress_is_clamped_for_the_indicator() {
    assert_eq!(progress(-1.0, 64.0), 0.0);
    assert_eq!(progress(0.0, 64.0), 0.0);
    assert_eq!(progress(32.0, 64.0), 0.5);
    assert_eq!(progress(128.0, 64.0), 1.0);
    assert_eq!(progress(32.0, 0.0), 0.0);
}

#[test]
fn a_strong_drag_reaches_the_threshold() {
    let metrics = theme::palette(true).metrics;
    let pull = resistance(140.0, metrics.pull_limit);
    assert!(triggers(pull, metrics.pull_threshold), "{pull}");
}

mod hit_testing {
    use super::*;
    use iced::advanced::renderer::Headless;
    use iced::widget::{button, column, container, scrollable, text};
    use iced::{Fill, Size};

    thread_local! {
        static RENDERER: std::cell::OnceCell<&'static iced::Renderer> =
            const { std::cell::OnceCell::new() };
    }

    /// One adapter per test thread, leaked so wgpu teardown cannot run during
    /// thread-local destruction. Mirrors `elastic_scroll`'s harness.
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

    fn row(label: &str, message: Message) -> Element<'static, Message> {
        button(container(text(label.to_string())).width(Fill).height(48.0))
            .width(Fill)
            .padding(0)
            .on_press(message)
            .into()
    }

    struct Harness {
        element: Element<'static, Message>,
        tree: Tree,
        node: layout::Node,
        messages: Vec<Message>,
    }

    impl Harness {
        fn new() -> Self {
            let mut rows = column!().width(Fill).spacing(0);
            for (index, label) in ["A", "B", "C", "D"].iter().enumerate() {
                rows = rows.push(row(label, Message::Toast(format!("r{index}"))));
            }
            let scroller: Element<'static, Message> =
                scrollable(rows).width(Fill).height(Fill).into();
            let mut element = wrap(scroller, Message::Refresh);
            let mut tree = Tree::new(&element);
            let node = with_renderer(|renderer| {
                element.as_widget_mut().layout(
                    &mut tree,
                    renderer,
                    &layout::Limits::new(Size::ZERO, Size::new(300.0, 200.0)),
                )
            });
            Self {
                element,
                tree,
                node,
                messages: Vec::new(),
            }
        }

        fn send(&mut self, event: Event, position: Point) {
            let cursor = mouse::Cursor::Available(position);
            let mut shell = Shell::new(&mut self.messages);
            let Self {
                element,
                tree,
                node,
                ..
            } = self;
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
        }

        fn touch(&mut self, event: fn(touch::Finger, Point) -> Event, position: Point) {
            self.send(event(touch::Finger(1), position), position);
        }

        /// The current pull displacement the wrapper would draw with.
        fn pull(&self) -> f32 {
            self.tree.state.downcast_ref::<State>().pull
        }
    }

    fn pressed(id: touch::Finger, position: Point) -> Event {
        Event::Touch(touch::Event::FingerPressed { id, position })
    }
    fn moved(id: touch::Finger, position: Point) -> Event {
        Event::Touch(touch::Event::FingerMoved { id, position })
    }
    fn lifted(id: touch::Finger, position: Point) -> Event {
        Event::Touch(touch::Event::FingerLifted { id, position })
    }

    /// The list follows the finger while pulling, then springs back to rest
    /// on release: the offset is never held for the duration of the refresh.
    #[test]
    #[ignore = "requires a headless wgpu adapter; run explicitly with --ignored"]
    fn the_list_snaps_back_after_a_refresh_pull() {
        let mut harness = Harness::new();
        harness.touch(pressed, Point::new(150.0, 40.0));
        for y in [60.0, 90.0, 120.0, 160.0] {
            harness.touch(moved, Point::new(150.0, y));
        }
        assert!(
            harness.pull() > 0.0,
            "the list follows the finger while dragging"
        );

        harness.touch(lifted, Point::new(150.0, 160.0));
        assert!(
            harness
                .messages
                .iter()
                .any(|m| matches!(m, Message::Refresh)),
            "the pull past the threshold must trigger a refresh"
        );
        assert_eq!(harness.pull(), 0.0, "the list must spring back on release");
    }
}

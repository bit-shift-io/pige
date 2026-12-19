//! Smooth touch scrolling for iced's scrollable, without patching iced.
//!
//! On Android the iced shell hands a frame's touch events over as one batch,
//! and every event in the batch sees the same cursor: the last finger's
//! position. iced's scrollable reads that cursor, not the event, so all but
//! the first move of a frame scroll by nothing, and it measures fling speed
//! between moves that arrive together, so a swipe flings weakly or not at
//! all.
//!
//! This wrapper sits between a screen and its scrollable and fixes what the
//! scrollable sees:
//!
//! - each touch event goes down with a cursor at that finger's own position;
//! - a finger's moves are merged into one per frame, delivered just before
//!   the frame is drawn, so the scrollable measures speed over a whole frame
//!   of real movement. A press, lift or loss first delivers the finger's
//!   pending move, so no distance is lost.
//!
//! Content inside the scrollable (buttons, the rendered-mail page) sees the
//! same corrected events.

use iced::advanced::widget::{Operation, Tree, tree};
use iced::advanced::{Clipboard, Layout, Shell, Widget, layout, mouse, renderer};
use iced::{Element, Event, Length, Point, Rectangle, Size, Vector, touch, window};

use crate::Message;

/// Wrap a scrollable (or anything holding one) so touch scrolling follows
/// the finger and flings properly.
pub fn wrap<'a>(child: impl Into<Element<'a, Message>>) -> Element<'a, Message> {
    Element::new(TouchScroll {
        child: child.into(),
    })
}

struct TouchScroll<'a> {
    child: Element<'a, Message>,
}

/// Each finger's latest position not yet delivered to the child.
#[derive(Default)]
struct State {
    pending: Vec<(touch::Finger, Point)>,
}

impl TouchScroll<'_> {
    #[allow(clippy::too_many_arguments)]
    fn forward(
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
        self.child.as_widget_mut().update(
            &mut tree.children[0],
            event,
            layout,
            cursor,
            renderer,
            clipboard,
            shell,
            viewport,
        );
    }

    /// Deliver pending moves (all fingers, or just `only`) on their own
    /// shell, so a capture by the child does not mark the event that
    /// triggered the delivery (a redraw, or another finger) as captured.
    #[allow(clippy::too_many_arguments)]
    fn flush(
        &mut self,
        tree: &mut Tree,
        only: Option<touch::Finger>,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        clipboard: &mut dyn Clipboard,
        shell: &mut Shell<'_, Message>,
        viewport: &Rectangle,
    ) {
        let state = tree.state.downcast_mut::<State>();
        let moves: Vec<(touch::Finger, Point)> = match only {
            Some(id) => {
                let mine = state
                    .pending
                    .iter()
                    .copied()
                    .filter(|(finger, _)| *finger == id)
                    .collect();
                state.pending.retain(|(finger, _)| *finger != id);
                mine
            }
            None => std::mem::take(&mut state.pending),
        };
        for (id, position) in moves {
            let mut messages = Vec::new();
            let mut inner = Shell::new(&mut messages);
            self.forward(
                tree,
                &Event::Touch(touch::Event::FingerMoved { id, position }),
                layout,
                mouse::Cursor::Available(position),
                renderer,
                clipboard,
                &mut inner,
                viewport,
            );
            let redraw = inner.redraw_request();
            let layout_invalid = inner.is_layout_invalid();
            let widgets_invalid = inner.are_widgets_invalid();
            drop(inner);
            for message in messages {
                shell.publish(message);
            }
            shell.request_redraw_at(redraw);
            if layout_invalid {
                shell.invalidate_layout();
            }
            if widgets_invalid {
                shell.invalidate_widgets();
            }
        }
    }
}

impl Widget<Message, iced::Theme, iced::Renderer> for TouchScroll<'_> {
    fn size(&self) -> Size<Length> {
        self.child.as_widget().size()
    }

    fn size_hint(&self) -> Size<Length> {
        self.child.as_widget().size_hint()
    }

    fn tag(&self) -> tree::Tag {
        tree::Tag::of::<State>()
    }

    fn state(&self) -> tree::State {
        tree::State::new(State::default())
    }

    fn children(&self) -> Vec<Tree> {
        vec![Tree::new(&self.child)]
    }

    fn diff(&self, tree: &mut Tree) {
        tree.diff_children(std::slice::from_ref(&self.child));
    }

    fn layout(
        &mut self,
        tree: &mut Tree,
        renderer: &iced::Renderer,
        limits: &layout::Limits,
    ) -> layout::Node {
        self.child
            .as_widget_mut()
            .layout(&mut tree.children[0], renderer, limits)
    }

    fn operate(
        &mut self,
        tree: &mut Tree,
        layout: Layout<'_>,
        renderer: &iced::Renderer,
        operation: &mut dyn Operation,
    ) {
        self.child
            .as_widget_mut()
            .operate(&mut tree.children[0], layout, renderer, operation);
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
        match event {
            Event::Touch(touch::Event::FingerMoved { id, position }) => {
                // Hold it until the frame is drawn; a later move of the same
                // finger in this batch replaces it.
                let state = tree.state.downcast_mut::<State>();
                match state.pending.iter_mut().find(|(finger, _)| finger == id) {
                    Some(entry) => entry.1 = *position,
                    None => state.pending.push((*id, *position)),
                }
                shell.request_redraw();
            }
            Event::Touch(
                touch::Event::FingerPressed { id, position }
                | touch::Event::FingerLifted { id, position }
                | touch::Event::FingerLost { id, position },
            ) => {
                self.flush(
                    tree,
                    Some(*id),
                    layout,
                    renderer,
                    clipboard,
                    shell,
                    viewport,
                );
                self.forward(
                    tree,
                    event,
                    layout,
                    mouse::Cursor::Available(*position),
                    renderer,
                    clipboard,
                    shell,
                    viewport,
                );
            }
            Event::Window(window::Event::RedrawRequested(_)) => {
                self.flush(tree, None, layout, renderer, clipboard, shell, viewport);
                self.forward(
                    tree, event, layout, cursor, renderer, clipboard, shell, viewport,
                );
            }
            _ => self.forward(
                tree, event, layout, cursor, renderer, clipboard, shell, viewport,
            ),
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
        self.child.as_widget().draw(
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
        self.child.as_widget().mouse_interaction(
            &tree.children[0],
            layout,
            cursor,
            viewport,
            renderer,
        )
    }

    fn overlay<'b>(
        &'b mut self,
        tree: &'b mut Tree,
        layout: Layout<'b>,
        renderer: &iced::Renderer,
        viewport: &Rectangle,
        translation: Vector,
    ) -> Option<iced::advanced::overlay::Element<'b, Message, iced::Theme, iced::Renderer>> {
        self.child.as_widget_mut().overlay(
            &mut tree.children[0],
            layout,
            renderer,
            viewport,
            translation,
        )
    }
}

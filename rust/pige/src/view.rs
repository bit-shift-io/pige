//! Composes the navigation, list and reader panes for one frame.

use iced::widget::{MouseArea, container, row, space, stack};
use iced::window;
use iced::{Alignment, Element, Fill};

use crate::app::App;
use crate::components::{self, PaneTone};
use crate::layout::{Breakpoint, LIST_WIDTH, NAV_WIDTH, Panes, panes_for};
use crate::message::Message;
use crate::overlay::Overlay;
use crate::theme;

impl App {
    pub(crate) fn view(&self, _window: window::Id) -> Element<'_, Message> {
        theme::set_active(theme::palette(self.dark));
        theme::set_scrollbars_visible(self.scrollbars_visible());

        let breakpoint = Breakpoint::from_width(self.size.width);
        let reading = self.snapshot.selected_conversation.is_some();
        let panes = panes_for(breakpoint, self.drawer_open, reading);
        let base = if self.accounts_open {
            crate::screens::accounts::screen(self)
        } else if self.advanced_open {
            crate::screens::advanced::view(self)
        } else if self.settings_open {
            crate::screens::settings::screen(self)
        } else {
            self.content(breakpoint, panes)
        };
        // On compact widths the composer takes the whole window; on wider
        // breakpoints it is a navigation step in the reader pane slot (see
        // `content`), so the list stays visible beside it.
        let mut root: Element<'_, Message> = match &self.compose {
            Some(compose) if breakpoint == Breakpoint::Compact => {
                crate::screens::compose::screen(self, compose)
            }
            _ => base,
        };

        if self.toast.current.is_some() {
            root = stack![root, self.toast_overlay()].into();
        }
        if let Some(overlay) = &self.overlay {
            root = stack![root, self.overlay_view(overlay, breakpoint)].into();
        }
        if panes.nav && breakpoint != Breakpoint::Expanded {
            root = stack![root, self.drawer()].into();
        }

        // Android draws the app edge-to-edge, so inset the whole shell
        // (including drawers and overlays) by the system-bar and keyboard
        // insets. On desktop these insets are zero.
        container(root)
            .width(Fill)
            .height(Fill)
            .padding(self.insets)
            .into()
    }

    /// The modal drawn over everything but the navigation drawer.
    fn overlay_view<'a>(
        &'a self,
        overlay: &'a Overlay,
        breakpoint: Breakpoint,
    ) -> Element<'a, Message> {
        use crate::screens::{advanced, reader, settings};
        match overlay {
            Overlay::ReaderMenu => reader::reader_menu(self, self.reader_pane_width(breakpoint)),
            Overlay::AttachmentPreview(preview) => reader::attachment_preview_modal(preview),
            Overlay::MovePicker => reader::move_picker_modal(self),
            Overlay::DeleteConfirm => reader::delete_confirm_modal(),
            Overlay::RestorePicker(names) => advanced::restore_picker_modal(names),
            Overlay::RestoreConfirm(name) => advanced::restore_confirm_modal(name),
            Overlay::ResetConfirm => advanced::reset_confirm_modal(),
            Overlay::LearningConfirm(confirm) => {
                let id = match confirm {
                    crate::app::LearningConfirm::Clear(id)
                    | crate::app::LearningConfirm::Rebuild(id) => id,
                };
                let paused = self
                    .snapshot
                    .accounts
                    .iter()
                    .find(|account| &account.id == id)
                    .is_some_and(|account| account.learning_paused);
                settings::learning_confirm_modal(confirm, paused)
            }
        }
    }

    fn content(&self, breakpoint: Breakpoint, panes: Panes) -> Element<'_, Message> {
        let mut layout = row![].width(Fill).height(Fill);

        if panes.nav && breakpoint == Breakpoint::Expanded {
            layout = layout.push(crate::screens::navigation::navigation(self));
            layout = layout.push(components::divider());
        }
        if panes.list {
            layout = layout.push(crate::screens::message_list::list_pane(
                self,
                breakpoint,
                panes.reader,
            ));
        }
        if panes.reader {
            // A divider only separates panes that are shown together; on compact
            // the reader replaces the list and sits on its own.
            if panes.list {
                layout = layout.push(components::divider());
            }
            // An open composer is a navigation step in the reader's slot; on
            // compact the full-screen composer above already replaced `base`.
            // With a conversation open it docks under the reader instead.
            if let Some(compose) = &self.compose {
                if self.compose_is_docked(breakpoint) {
                    layout = layout.push(self.docked_reader_column(compose, breakpoint));
                } else {
                    layout = layout.push(crate::screens::compose::screen(self, compose));
                }
            } else {
                layout = layout.push(crate::screens::reader::reader_pane(
                    self,
                    self.reader_pane_width(breakpoint),
                ));
            }
        }

        // Compose lives in the app bar on every width; a floating button would
        // cover the newest message and duplicate that action.
        container(layout)
            .width(Fill)
            .height(Fill)
            .style(components::pane_style(PaneTone::Page))
            .into()
    }

    /// The reader pane's width in logical points for a breakpoint, from the
    /// window size and the fixed pane widths. Used both to lay the pane out and
    /// to decide how many toolbar actions fit before the overflow.
    pub(crate) fn reader_pane_width(&self, breakpoint: Breakpoint) -> f32 {
        let content = (self.size.width - self.insets.left - self.insets.right).max(0.0);
        let border = theme::active().metrics.border_width;
        match breakpoint {
            Breakpoint::Compact => content,
            Breakpoint::Medium => (content - LIST_WIDTH - border).max(0.0),
            Breakpoint::Expanded => (content - NAV_WIDTH - border - LIST_WIDTH - border).max(0.0),
        }
    }

    /// The reader pane column's height in logical points: the window content
    /// area between the system-bar insets. The docked composer's split is a
    /// fraction of this.
    pub(crate) fn reader_pane_height(&self) -> f32 {
        (self.size.height - self.insets.top - self.insets.bottom).max(0.0)
    }

    /// Whether the open composer renders docked under the reader: a
    /// conversation is open on a desktop width. Compact keeps the
    /// full-screen composer.
    pub(crate) fn compose_is_docked(&self, breakpoint: Breakpoint) -> bool {
        self.compose.is_some()
            && self.snapshot.selected_conversation.is_some()
            && breakpoint != Breakpoint::Compact
    }

    /// The reader pane with the composer docked under it: reader above
    /// (Fill), a drag divider, the composer below (Fixed). While a drag is
    /// active a transparent overlay covers the whole column so move events
    /// report stable absolute coordinates — the divider strip itself
    /// teleports under the cursor as the split changes.
    fn docked_reader_column<'a>(
        &'a self,
        compose: &'a crate::screens::compose::ComposeState,
        breakpoint: Breakpoint,
    ) -> Element<'a, Message> {
        let palette = theme::active();
        let reader = crate::screens::reader::reader_pane(self, self.reader_pane_width(breakpoint));
        let mut column = iced::widget::column![reader].width(Fill).height(Fill);
        if !self.dock.collapsed {
            let hairline = components::horizontal_divider();
            // A taller transparent hit area around the hairline keeps the
            // divider grabbable without pixel-hunting.
            let strip = MouseArea::new(
                container(hairline)
                    .width(Fill)
                    .height(palette.space.sm)
                    .align_y(Alignment::Center),
            )
            .on_press(Message::ComposeDividerGrabbed)
            .on_release(Message::ComposeDividerReleased);
            column = column.push(strip);
        }
        column = column.push(crate::screens::compose::docked_screen(self, compose));
        if self.dock.dragging {
            let overlay = MouseArea::new(container(space()).width(Fill).height(Fill))
                .on_move(|point: iced::Point| Message::ComposeDividerDragged { y: point.y })
                .on_release(Message::ComposeDividerReleased);
            return stack![column, overlay].into();
        }
        column.into()
    }

    fn drawer(&self) -> Element<'_, Message> {
        let scrim = MouseArea::new(
            container(space())
                .width(Fill)
                .height(Fill)
                .style(components::scrim_style()),
        )
        .on_press(Message::CloseDrawer);

        row![crate::screens::navigation::navigation(self), scrim]
            .width(Fill)
            .height(Fill)
            .into()
    }

    /// The shared toast: a small dark card centred at the bottom, over the
    /// current screen and inside the system-bar insets.
    fn toast_overlay(&self) -> Element<'_, Message> {
        let palette = theme::active();
        let Some((_, message)) = &self.toast.current else {
            return space().into();
        };
        let margin = palette.metrics.toast_margin;
        let insets = self.insets;
        container(components::toast(message))
            .width(Fill)
            .height(Fill)
            .align_x(Alignment::Center)
            .align_y(Alignment::End)
            .padding(iced::Padding {
                top: 0.0,
                right: insets.right + margin,
                bottom: insets.bottom + margin,
                left: insets.left + margin,
            })
            .into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use iced::window;

    /// The shell must build with the composer open at every breakpoint: it is
    /// full-screen on compact and sits in the reader pane slot on wider
    /// windows. A broken dispatch shows up as a panic here.
    #[test]
    fn the_shell_builds_with_the_composer_open_at_every_breakpoint() {
        for width in [600.0, 900.0, 1300.0] {
            let mut app = App::for_test();
            app.size = iced::Size::new(width, 800.0);
            app.selected_account = Some(pige_core::account::AccountId("acc".into()));
            let _ = app.update(Message::Compose);
            assert!(app.compose.is_some());

            let _ = app.view(window::Id::unique());
        }
    }

    /// The composer docks under the reader exactly when a conversation is
    /// open on a desktop width; compact stays full-screen.
    #[test]
    fn the_composer_docks_under_the_reader_when_a_conversation_is_open() {
        use pige_core::api::ConversationDetail;
        use pige_core::mail::ThreadId;

        let mut app = App::for_test();
        use crate::screens::compose::ComposeState;
        app.compose = Some(ComposeState::new(pige_core::account::AccountId(
            "acc".into(),
        )));
        // No conversation: the full-pane composer on every desktop width.
        assert!(!app.compose_is_docked(Breakpoint::Expanded));
        app.snapshot.selected_conversation = Some(ConversationDetail {
            thread_id: ThreadId("t".into()),
            account_id: pige_core::account::AccountId("acc".into()),
            subject: "s".into(),
            messages: Vec::new(),
        });
        assert!(app.compose_is_docked(Breakpoint::Expanded));
        assert!(app.compose_is_docked(Breakpoint::Medium));
        // Compact never docks: the full-screen composer above already covers
        // the window.
        assert!(!app.compose_is_docked(Breakpoint::Compact));

        // The docked shell (expanded and collapsed) builds without panic.
        app.size = iced::Size::new(1300.0, 800.0);
        let _ = app.view(window::Id::unique());
        app.dock.collapsed = true;
        let _ = app.view(window::Id::unique());
        // The mid-drag shell too: the column with its transparent drag
        // overlay mounted above it.
        app.dock.collapsed = false;
        let _ = app.update(Message::ComposeDividerGrabbed);
        let _ = app.view(window::Id::unique());
    }
}

#[cfg(test)]
mod perf {
    use super::*;
    use iced::window;
    use pige_core::account::AccountId;
    use pige_core::api::ConversationSummary;
    use pige_core::mail::ThreadId;
    use std::time::Instant;

    /// What iced does per frame once the widget tree exists: rebuild the view,
    /// diff it into the persistent tree (text stays cached) and lay it out.
    fn warm_tree_frame(app: &App) {
        use iced::advanced::{layout, widget::Tree};
        let renderer = crate::test_support::headless_renderer();
        let size = app.size;
        let limits = layout::Limits::new(iced::Size::ZERO, size);
        let mut element = app.view(window::Id::unique());
        let mut tree = Tree::new(&element);
        let _ = element
            .as_widget_mut()
            .layout(&mut tree, &renderer, &limits);
        let mut samples = Vec::new();
        for _ in 0..100 {
            let start = Instant::now();
            let mut next = app.view(window::Id::unique());
            tree.diff(next.as_widget());
            let _ = next.as_widget_mut().layout(&mut tree, &renderer, &limits);
            samples.push(start.elapsed());
        }
        samples.sort_unstable();
        let at = |q: usize| samples[samples.len() * q / 100];
        println!(
            "persistent tree, view+diff+layout: p10 {:?} p25 {:?} p50 {:?} p75 {:?} p90 {:?}",
            at(10),
            at(25),
            at(50),
            at(75),
            at(90)
        );
    }

    /// Measurement, not a gate: `cargo test -p pige --release view_build -- --ignored --nocapture`.
    /// Builds the whole widget tree for a 200-row list, with the row cache warm
    /// (what a spinner frame now pays) and cold (what it used to pay).
    #[test]
    #[ignore = "measurement"]
    fn view_build_with_warm_and_cold_row_cache() {
        let mut app = App::for_test();
        app.size = iced::Size::new(1300.0, 900.0);
        app.snapshot.conversations = (0..200)
            .map(|index| ConversationSummary {
                thread_id: ThreadId(format!("t{index}")),
                account_id: AccountId("acc".into()),
                subject: format!("Subject number {index} with some more words in it"),
                sender: format!("Sender Name {index}"),
                snippet: "A snippet of the body that fills the third line of the row.".into(),
                date: 1_700_000_000 + i64::from(index),
                unread: index % 3 == 0,
                message_count: 1 + (index % 4) as u32,
                has_attachments: index % 5 == 0,
            })
            .collect();
        app.refresh_list_rows();

        let time = |label: &str, app: &App| {
            let start = Instant::now();
            for _ in 0..100 {
                std::hint::black_box(app.view(window::Id::unique()));
            }
            println!("{label}: {:?} per view()", start.elapsed() / 100);
        };
        time("warm row cache", &app);
        warm_tree_frame(&app);
        // A revision mismatch forces the per-frame fallback (the old behaviour).
        app.list_rows = Default::default();
        app.snapshot.revision = 1;
        time("cold (rows rebuilt every frame)", &app);
    }
}

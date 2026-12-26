//! Window, scrolling, toasts and other shell-level messages.

use super::*;

impl App {
    pub(super) fn update_shell(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Snapshot(snapshot) => self.apply_snapshot(snapshot),
            Message::Resized(size) => {
                self.size = size;
                if Breakpoint::from_width(size.width) == Breakpoint::Expanded {
                    self.drawer_open = false;
                }
            }
            Message::Insets(insets) => self.insets = insets,
            Message::SystemScale(scale) => self.apply_system_scale(scale),
            Message::Tick => {
                // Relative dates ("Yesterday", "14:05") move on with the clock.
                self.refresh_list_rows();
                // Keep SQLite work off the UI thread; the executor produces a
                // snapshot and delivers it as a normal message.
                return Task::perform(snapshot_blocking(), Message::Snapshot);
            }
            Message::Scrolled(offset) => self.note_scroll(offset),
            Message::ListScrolled(offset) => {
                self.note_scroll(offset);
                follow_scroll(&mut self.list_bar, self.settings.collapse_app_bar, offset);
            }
            Message::ReaderScrolled(offset) => {
                self.note_scroll(offset);
                follow_scroll(&mut self.reader_bar, self.settings.collapse_app_bar, offset);
            }
            Message::BarTick => {
                let now = std::time::Instant::now();
                self.list_bar.tick(now);
                self.reader_bar.tick(now);
            }
            Message::ScrollTick => {
                if self
                    .scroll
                    .last
                    .is_some_and(|last| last.elapsed() >= crate::app::SCROLLBAR_IDLE)
                {
                    self.scroll.last = None;
                }
            }
            Message::ToggleDrawer => self.drawer_open = true,
            Message::CloseDrawer => self.drawer_open = false,
            Message::Shortcut(key, modifiers) => return self.shortcut(key, modifiers),
            Message::Back => {
                if self.overlay.is_some() {
                    self.overlay = None;
                } else if let Some(key) = self
                    .compose
                    .as_ref()
                    .and_then(ComposeState::active_suggestion_key)
                    .cloned()
                {
                    return Task::done(Message::RecipientSuggestionDismissed(key));
                } else if self.compose.is_some() {
                    return self.close_compose();
                } else if self.accounts_open {
                    self.accounts_open = false;
                    self.accounts.close_form();
                    self.accounts.confirm_remove = None;
                } else if self.advanced_open {
                    self.advanced_open = false;
                } else if self.settings_open {
                    self.settings_open = false;
                } else if self.drawer_open {
                    self.drawer_open = false;
                } else if self.snapshot.selected_conversation.is_some() {
                    return self.reader_back();
                } else if self.search_open {
                    self.search_open = false;
                    self.search.clear();
                    self.search_results.clear();
                }
            }
            Message::Error(error) => return self.show_toast(error),
            Message::Toast(message) => return self.show_toast(message),
            Message::ToastExpired(generation) => self.toast.expire(generation),
            Message::WindowScale(scale) => {
                if scale.is_finite() && scale > 0.0 {
                    self.html.window_scale = Some(scale);
                }
            }
            Message::SystemTheme(mode) => {
                if self.settings.theme == ThemeMode::System
                    && let Some(dark) = system_theme_dark(mode)
                {
                    self.set_dark(dark);
                }
            }
            Message::Noop => {}
            #[allow(unreachable_patterns)]
            other => unreachable!("shell: unrouted message {other:?}"),
        }

        Task::none()
    }
}

//! Settings, Advanced (backup, restore, reset) and recipient learning.

use super::*;

impl App {
    pub(super) fn update_settings(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::Settings => {
                self.drawer_open = false;
                self.accounts_open = false;
                self.settings_open = true;
                // The settings list edits labels through the shared account
                // actions, so seed their drafts from the authoritative snapshot.
                self.accounts.open(&self.snapshot);
                // Read the stored settings off the UI thread; `SettingsLoaded`
                // fills in the screen once the query finishes.
                return Task::perform(async { api::settings() }, Message::SettingsLoaded);
            }
            Message::SettingsLoaded(settings) => {
                self.settings = settings;
                self.settings_sync = self.settings.sync_minutes.to_string();
                match self.settings.theme {
                    ThemeMode::Light => self.set_dark(false),
                    ThemeMode::Dark => self.set_dark(true),
                    ThemeMode::System => {
                        return iced::system::theme().map(Message::SystemTheme);
                    }
                }
            }
            Message::CloseSettings => {
                self.settings_open = false;
                self.advanced_open = false;
            }
            Message::OpenAdvanced => self.advanced_open = true,
            Message::CloseAdvanced => self.advanced_open = false,
            Message::Advanced(row) => {
                use crate::screens::advanced::Row;
                match row {
                    Row::Backup => {
                        return Task::perform(api::backup_config(), Message::BackupDone);
                    }
                    Row::Restore => {
                        // Backups written by a previous install are hidden from
                        // the scoped query until "All files access" is granted,
                        // so the permission is checked before listing.
                        return Task::perform(
                            async { crate::storage::has_all_files_access() },
                            Message::RestoreAccessChecked,
                        );
                    }
                    Row::FactoryReset => self.open_overlay(Overlay::ResetConfirm),
                }
            }
            Message::BackupDone(result) => {
                return self.show_toast(crate::screens::advanced::backup_message(&result));
            }
            Message::BackupsListed(result) => match result {
                Ok(names) if names.is_empty() => {
                    return self.show_toast(crate::screens::advanced::NO_BACKUPS.to_string());
                }
                Ok(names) => self.open_overlay(Overlay::RestorePicker(names)),
                Err(error) => return self.show_toast(error),
            },
            Message::RestoreAccessChecked(granted) => {
                if granted {
                    return Task::perform(api::list_backups(), Message::BackupsListed);
                }
                return Task::perform(
                    async { crate::storage::request_all_files_access() },
                    Message::RestoreAccessRequested,
                );
            }
            Message::RestoreAccessRequested(result) => {
                let message = match result {
                    Ok(()) => crate::screens::advanced::NEEDS_ALL_FILES_ACCESS.to_string(),
                    Err(error) => error,
                };
                return self.show_toast(message);
            }
            Message::RestoreChosen(name) => {
                // The picker closes and the confirmation opens; nothing is
                // replaced until Restore is confirmed.
                self.open_overlay(Overlay::RestoreConfirm(name));
            }
            Message::RestoreConfirmed => {
                let Some(name) = self.take_restore_confirm() else {
                    return Task::none();
                };
                let restore_name = name.clone();
                return Task::perform(
                    async move { api::restore_config(restore_name).await },
                    move |result| Message::RestoreDone(name.clone(), result),
                );
            }
            Message::RestoreCancelled => {
                self.dismiss(OverlayKind::RestorePicker);
                self.dismiss(OverlayKind::RestoreConfirm);
            }
            Message::RestoreDone(name, result) => {
                let message = crate::screens::advanced::restore_message(&result, &name);
                self.dismiss(OverlayKind::RestorePicker);
                self.dismiss(OverlayKind::RestoreConfirm);
                if let Ok(outcome) = result {
                    self.apply_config_outcome(outcome);
                }
                return self.show_toast(message);
            }
            Message::ResetConfirmed => {
                self.dismiss(OverlayKind::ResetConfirm);
                return Task::perform(api::factory_reset(), Message::ResetDone);
            }
            Message::ResetCancelled => self.dismiss(OverlayKind::ResetConfirm),
            Message::ResetDone(result) => {
                self.dismiss(OverlayKind::ResetConfirm);
                match result {
                    Ok(outcome) => {
                        let mut message = "The app was reset.".to_string();
                        for warning in &outcome.warnings {
                            message.push(' ');
                            message.push_str(warning);
                        }
                        self.apply_config_outcome(outcome);
                        return self.show_toast(message);
                    }
                    Err(error) => return self.show_toast(error),
                }
            }
            Message::SettingsSyncChanged(value) => self.settings_sync = value,
            Message::SettingsNotificationsToggled(on) => self.settings.notifications = on,
            Message::SettingsBackgroundSyncToggled(on) => self.settings.background_sync = on,
            Message::SettingsPrefetchToggled(on) => self.settings.prefetch_bodies = on,
            Message::SettingsThemeChanged(mode) => {
                self.settings.theme = mode;
                match mode {
                    ThemeMode::Light => self.set_dark(false),
                    ThemeMode::Dark => self.set_dark(true),
                    ThemeMode::System => {
                        return iced::system::theme().map(Message::SystemTheme);
                    }
                }
            }
            Message::SettingsListStyleChanged(style) => self.settings.list_style = style,
            Message::SettingsCollapseBarToggled(on) => {
                self.settings.collapse_app_bar = on;
                // Turning it off must not strand a half-hidden bar.
                self.list_bar.reset();
                self.reader_bar.reset();
            }
            Message::SettingsHtmlEngineChanged(engine) => self.settings.html_engine = engine,
            Message::SettingsSave => {
                let minutes = self
                    .settings_sync
                    .trim()
                    .parse()
                    .unwrap_or(self.settings.sync_minutes);
                self.settings.sync_minutes = Settings::clamp_minutes(minutes);
                self.settings_sync = self.settings.sync_minutes.to_string();
                // Write the settings off the UI thread; `SettingsSaved` reports
                // the result and reschedules background sync.
                let settings = self.settings.clone();
                return Task::perform(
                    async move { api::save_settings(&settings) },
                    Message::SettingsSaved,
                );
            }
            Message::LearningPause(id, paused) => {
                let copy = if paused {
                    "Recipient learning paused."
                } else {
                    "Recipient learning resumed."
                };
                return Task::perform(
                    async move { api::pause_learning(&id, paused) },
                    move |result| Message::LearningActionDone(copy.to_string(), result),
                );
            }
            Message::LearningClear(id) => {
                self.open_overlay(Overlay::LearningConfirm(LearningConfirm::Clear(id)));
            }
            Message::LearningRebuild(id) => {
                self.open_overlay(Overlay::LearningConfirm(LearningConfirm::Rebuild(id)));
            }
            Message::LearningClearConfirmed => {
                let Some(LearningConfirm::Clear(id)) = self.take_learning_confirm() else {
                    return Task::none();
                };
                return Task::perform(
                    async move { api::clear_learned_recipients(&id) },
                    |result| {
                        Message::LearningActionDone(
                            "Recipient suggestions cleared.".to_string(),
                            result,
                        )
                    },
                );
            }
            Message::LearningRebuildConfirmed => {
                let Some(LearningConfirm::Rebuild(id)) = self.take_learning_confirm() else {
                    return Task::none();
                };
                return Task::perform(
                    async move { api::rebuild_learned_recipients(&id) },
                    |result| {
                        Message::LearningActionDone(
                            "Recipient suggestions rebuilt.".to_string(),
                            result,
                        )
                    },
                );
            }
            Message::LearningActionCancelled => self.dismiss(OverlayKind::LearningConfirm),
            Message::LearningActionDone(copy, result) => match result {
                Ok(()) => {
                    let toast = self.show_toast(copy);
                    return Task::batch([
                        toast,
                        Task::perform(snapshot_blocking(), Message::Snapshot),
                    ]);
                }
                Err(error) => return self.show_toast(error),
            },
            Message::SettingsSaved(result) => match result {
                Ok(()) => {
                    crate::platform::apply_background_sync(
                        self.settings.background_sync,
                        self.settings.sync_minutes,
                    );
                    return self.show_toast("Settings saved.".to_string());
                }
                Err(error) => return self.show_toast(error),
            },
            #[allow(unreachable_patterns)]
            other => unreachable!("settings: unrouted message {other:?}"),
        }

        Task::none()
    }
}

//! The account screen: forms, sign-in flows and removal.

use super::*;

impl App {
    pub(super) fn update_accounts(&mut self, message: Message) -> Task<Message> {
        match message {
            Message::OpenAccounts => {
                // Accounts opens over Settings, so Back returns there.
                self.drawer_open = false;
                self.accounts_open = true;
                self.accounts.open(&self.snapshot);
                // First run goes straight to the form; afterwards the screen
                // shows the list so labels and removals are one click away.
                if self.snapshot.accounts.is_empty() {
                    let google_available = provider_available(&self.snapshot, GMAIL_PROVIDER);
                    let proton_available = provider_available(&self.snapshot, PROTON_PROVIDER);
                    self.accounts
                        .start_new_with_providers(google_available, proton_available);
                }
            }
            Message::CloseAccounts => {
                self.accounts_open = false;
                self.accounts.close_form();
                self.accounts.confirm_remove = None;
            }
            Message::AccountNew => {
                let google_available = provider_available(&self.snapshot, GMAIL_PROVIDER);
                let proton_available = provider_available(&self.snapshot, PROTON_PROVIDER);
                self.accounts
                    .start_new_with_providers(google_available, proton_available);
            }
            Message::AccountEdit(id) => {
                return Task::perform(async move { api::account(&id) }, Message::AccountLoaded);
            }
            Message::AccountLoaded(result) => match result {
                Ok(account) => self.accounts.edit(&account),
                Err(error) => return self.show_toast(error),
            },
            Message::AccountCancel => {
                let attempt = self
                    .accounts
                    .form
                    .as_ref()
                    .and_then(|form| form.proton_attempt.clone());
                self.accounts.close_form();
                if let Some(attempt) = attempt {
                    return Task::perform(
                        async move {
                            let _ = api::cancel_auth(&attempt).await;
                        },
                        |_| Message::Noop,
                    );
                }
            }
            Message::AccountFieldChanged(field, value) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    let old_email = form.email.clone();
                    form.apply_field(field, value);
                    if field == AccountField::Email
                        && (form.username.is_empty() || form.username == old_email)
                    {
                        form.username = form.email.clone();
                    }
                }
            }
            Message::TogglePasswordVisible => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.show_password = !form.show_password;
                }
            }
            Message::AccountPasswordChanged(password) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.apply_field(AccountField::Password, password.into_inner());
                }
            }
            Message::AccountMethodChanged(method) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.choose_method(method);
                }
            }
            Message::AccountGoogleContactsToggled(enabled) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.google_contacts = enabled;
                }
            }
            Message::GoogleAuth {
                account,
                enable_contacts,
                switch_backend,
            } => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.busy = true;
                    form.test = TestState::Testing;
                }
                return Task::perform(
                    google_auth(account, enable_contacts, switch_backend),
                    Message::GoogleAuthFinished,
                );
            }
            Message::GoogleContactsToggle(account, enabled) => {
                return Task::perform(
                    set_google_contacts(account, enabled),
                    Message::GoogleAuthFinished,
                );
            }
            Message::GoogleAuthFinished(result) => match result {
                Ok(Some(snapshot)) => {
                    self.apply_snapshot(snapshot);
                    self.accounts.close_form();
                    self.accounts_open = false;
                    return prefetch_task();
                }
                Ok(None) => {
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = false;
                        form.test = TestState::Idle;
                    }
                    self.accounts.notice = Some("Google sign-in was cancelled.".to_string());
                }
                Err(error) => {
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = false;
                        form.test = TestState::Failed(error.clone());
                    }
                    return self.show_toast(error);
                }
            },
            Message::ProtonAuth {
                account,
                email,
                enable_contacts,
                resume,
            } => {
                // A list-row "Unlock / reconnect" starts from a summary with no
                // form open. Open the Proton pane first so a password/TOTP/
                // mailbox-unlock challenge has a visible prompt and answer
                // field instead of being silently discarded.
                if self.accounts.form.is_none()
                    && let Some(id) = account.as_ref()
                    && let Some(summary) = self
                        .snapshot
                        .accounts
                        .iter()
                        .find(|candidate| &candidate.id == id)
                {
                    self.accounts.start_proton_reconnect(summary);
                }
                self.accounts.proton_contacts_request = enable_contacts;
                if let Some(form) = self.accounts.form.as_mut() {
                    form.busy = true;
                    form.test = TestState::Idle;
                    form.clear_proton_challenge();
                }
                return Task::perform(
                    proton_start(account, email, enable_contacts, resume),
                    Message::ProtonAuthProgress,
                );
            }
            Message::ProtonAuthProgress(result) => match result {
                Ok(AuthProgress::Challenge { attempt, challenge }) => {
                    if let Some(form) = self.accounts.form.as_mut() {
                        if let AuthChallenge::Unsupported { reason } = &challenge {
                            form.test = TestState::Failed(reason.clone());
                        }
                        form.set_proton_challenge(attempt, challenge);
                    }
                }
                Ok(AuthProgress::Complete(authenticated)) => {
                    let enable_contacts = self.accounts.proton_contacts_request;
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = true;
                        form.clear_proton_challenge();
                    }
                    return Task::perform(
                        proton_finish(authenticated, enable_contacts),
                        Message::ProtonAuthFinished,
                    );
                }
                Ok(AuthProgress::Cancelled) => {
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = false;
                        form.clear_proton_challenge();
                    }
                    self.accounts.notice = Some("Proton sign-in was cancelled.".to_string());
                }
                Err(error) => {
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = false;
                        form.test = TestState::Failed(error.clone());
                    }
                    return self.show_toast(error);
                }
            },
            Message::ProtonAnswerChanged(password) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.proton_answer = password.into_inner();
                }
            }
            Message::ProtonAuthSubmit => {
                let Some(form) = self.accounts.form.as_mut() else {
                    return Task::none();
                };
                let (Some(attempt), Some(challenge)) =
                    (form.proton_attempt.clone(), form.proton_challenge.clone())
                else {
                    return Task::none();
                };
                if !form.proton_accepts_answer() {
                    return Task::none();
                }
                let answer = std::mem::take(&mut form.proton_answer);
                form.busy = true;
                form.test = TestState::Idle;
                return Task::perform(
                    proton_answer(attempt, challenge, answer),
                    Message::ProtonAuthProgress,
                );
            }
            Message::ProtonAuthFinished(result) => match result {
                Ok(Some(snapshot)) => {
                    self.apply_snapshot(snapshot);
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = false;
                        form.clear_proton_challenge();
                    }
                    self.accounts.close_form();
                    self.accounts_open = false;
                    return prefetch_task();
                }
                Ok(None) => {
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = false;
                        form.clear_proton_challenge();
                    }
                    self.accounts.notice = Some("Proton sign-in was cancelled.".to_string());
                }
                Err(error) => {
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = false;
                        form.test = TestState::Failed(error.clone());
                    }
                    return self.show_toast(error);
                }
            },
            Message::ProtonContactsToggled(enabled) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.proton_contacts = enabled;
                }
            }
            Message::ProtonContactsToggle(account, enabled) => {
                if enabled {
                    // Enabling contacts is an interactive Proton authorization,
                    // so it needs the same challenge pane as a reconnect.
                    if self.accounts.form.is_none()
                        && let Some(summary) = self
                            .snapshot
                            .accounts
                            .iter()
                            .find(|candidate| candidate.id == account)
                    {
                        self.accounts.start_proton_reconnect(summary);
                    }
                    self.accounts.proton_contacts_request = true;
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = true;
                        form.test = TestState::Idle;
                        form.clear_proton_challenge();
                    }
                    let email = self
                        .snapshot
                        .accounts
                        .iter()
                        .find(|candidate| candidate.id == account)
                        .map(|candidate| candidate.email.clone())
                        .unwrap_or_default();
                    return Task::perform(
                        proton_start(Some(account), email, true, true),
                        Message::ProtonAuthProgress,
                    );
                }
                return Task::perform(
                    async move {
                        api::set_contact_sync(
                            &account,
                            &ContactSourceId::from(pige_core::account::PROTON_CONTACTS_SOURCE_ID),
                            false,
                        )?;
                        Ok(Some(api::snapshot()))
                    },
                    Message::ProtonAuthFinished,
                );
            }
            Message::AccountPresetChanged(preset) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.choose_preset(preset);
                }
            }
            Message::AccountImapSecurityChanged(security) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.imap_security = security;
                    form.test = TestState::Idle;
                }
            }
            Message::AccountSmtpSecurityChanged(security) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.smtp_security = security;
                    form.test = TestState::Idle;
                }
            }
            Message::AccountTest => {
                let Some(form) = self.accounts.form.as_mut() else {
                    return Task::none();
                };
                if form.busy {
                    return Task::none();
                }
                let input = match form.to_input() {
                    Ok(input) => input,
                    Err(error) => {
                        form.test = TestState::Failed(error);
                        return Task::none();
                    }
                };
                form.busy = true;
                form.test = TestState::Testing;
                return Task::perform(
                    async move { api::test_account(&input).await },
                    Message::AccountTested,
                );
            }
            Message::AccountTested(result) => {
                if let Some(form) = self.accounts.form.as_mut() {
                    form.busy = false;
                    form.test = match result {
                        Ok(()) => TestState::Passed,
                        Err(error) => TestState::Failed(error),
                    };
                }
            }
            Message::AccountSave => {
                let Some(form) = self.accounts.form.as_mut() else {
                    return Task::none();
                };
                if form.busy {
                    return Task::none();
                }
                let input = match form.to_input() {
                    Ok(input) => input,
                    Err(error) => {
                        form.test = TestState::Failed(error);
                        return Task::none();
                    }
                };
                let editing = form.editing.clone();
                form.busy = true;
                form.test = TestState::Testing;
                return Task::perform(save_account(editing, input), Message::AccountSaved);
            }
            Message::AccountSaved(result) => match result {
                Ok(result) => {
                    self.apply_snapshot(result.snapshot);
                    self.accounts.close_form();
                    self.accounts_open = false;
                    let warning = result
                        .warning
                        .map(|warning| self.show_toast(warning))
                        .unwrap_or_else(Task::none);
                    let id = result.account_id;
                    let sync_id = id.clone();
                    let sync =
                        Task::perform(async move { api::sync_account(&sync_id).await }, move |r| {
                            Message::AccountSynced(id.clone(), r)
                        });
                    return Task::batch([warning, sync]);
                }
                Err(error) => {
                    if let Some(form) = self.accounts.form.as_mut() {
                        form.busy = false;
                        form.test = TestState::Failed(error.clone());
                    }
                    return self.show_toast(error);
                }
            },
            Message::AccountRemove(id) => {
                // The remove confirmation lives on the account screen, so a
                // remove started from settings hands off to it rather than
                // duplicating the dialog.
                if self.settings_open {
                    self.settings_open = false;
                    self.accounts_open = true;
                    self.accounts.open(&self.snapshot);
                }
                self.accounts.confirm_remove = Some(id);
            }
            Message::AccountSynced(id, result) => match result {
                Ok(snapshot) => {
                    self.apply_snapshot(snapshot);
                    return prefetch_task();
                }
                Err(error) => {
                    log::warn!("first sync {id}: {error}");
                    return self.show_toast(format!("First sync failed: {error}"));
                }
            },
            Message::AccountRemoveConfirmed(id) => {
                self.accounts.confirm_remove = None;
                return Task::perform(
                    async move { api::remove_account(&id).await },
                    Message::AccountRemoved,
                );
            }
            Message::AccountRemoveCancelled => self.accounts.confirm_remove = None,
            Message::AccountRemoved(result) => match result {
                Ok(snapshot) => {
                    self.apply_snapshot(snapshot);
                    self.accounts.open(&self.snapshot);
                    self.accounts.notice = Some("Account removed.".to_string());
                }
                Err(error) => return self.show_toast(error),
            },
            Message::AccountLabelDraft(id, value) => {
                self.accounts.label_drafts.insert(id, value);
            }
            Message::AccountLabelCommit(id) => {
                let Some(label) = self.accounts.label_drafts.get(&id).cloned() else {
                    return Task::none();
                };
                if label.trim().is_empty() {
                    return self.show_toast("Account label is required".to_string());
                }
                return Task::perform(
                    async move { api::rename_account(&id, &label).await },
                    Message::AccountLabelRenamed,
                );
            }
            Message::AccountLabelRenamed(result) => match result {
                Ok(snapshot) => {
                    self.apply_snapshot(snapshot);
                    self.accounts.open(&self.snapshot);
                    self.accounts.notice = Some("Account label updated.".to_string());
                }
                Err(error) => return self.show_toast(error),
            },
            Message::SetAccountColor(id, color) => {
                return Task::perform(
                    async move { api::set_account_color(&id, &color).await },
                    Message::AccountColorSet,
                );
            }
            Message::AccountColorSet(result) => match result {
                Ok(snapshot) => {
                    self.apply_snapshot(snapshot);
                    self.accounts.open(&self.snapshot);
                    self.accounts.notice = Some("Account colour updated.".to_string());
                }
                Err(error) => return self.show_toast(error),
            },
            #[allow(unreachable_patterns)]
            other => unreachable!("accounts: unrouted message {other:?}"),
        }

        Task::none()
    }
}

//! The account screen's list/form/confirmation state.

use std::collections::HashMap;

use pige_core::account::{Account, AccountId};
use pige_core::api::{AccountSummary, ModelSnapshot};

use super::*;

/// Everything the account screen remembers between messages.
#[derive(Debug, Default)]
pub struct AccountsState {
    /// The open add/edit form, if any.
    pub form: Option<AccountForm>,
    /// The account awaiting remove confirmation.
    pub confirm_remove: Option<AccountId>,
    /// An inline label draft per account, so the list can edit labels without
    /// needing the full account record.
    pub label_drafts: HashMap<AccountId, String>,
    /// A persistent (non-snackbar) note, such as "Account removed".
    pub notice: Option<String>,
    /// The contact opt-in carried by the in-flight Proton attempt. It is kept
    /// outside the form so a list-row "Enable Proton contacts" action finishes
    /// with the same intent even when no form is open.
    pub proton_contacts_request: bool,
}

impl AccountsState {
    /// Prepare the list for a freshly opened screen. Existing label edits are
    /// discarded because the snapshot is authoritative.
    pub fn open(&mut self, snapshot: &ModelSnapshot) {
        self.form = None;
        self.confirm_remove = None;
        self.label_drafts = snapshot
            .accounts
            .iter()
            .map(|account| (account.id.clone(), account.label.clone()))
            .collect();
    }

    pub fn start_new(&mut self) {
        self.start_new_with_google(false);
    }

    /// Start the add-account form. It always opens on IMAP/SMTP; the Google and
    /// Proton chips remain one tap away when this build offers them, so the
    /// availability flags no longer change the default.
    pub fn start_new_with_providers(&mut self, _google_available: bool, _proton_available: bool) {
        self.form = Some(AccountForm::new());
        self.confirm_remove = None;
        self.notice = None;
    }

    /// Backwards-compatible Google-only entry point used by older call sites.
    pub fn start_new_with_google(&mut self, google_available: bool) {
        self.start_new_with_providers(google_available, false);
    }

    pub fn edit(&mut self, account: &Account) {
        self.form = Some(AccountForm::from_account(account));
        self.confirm_remove = None;
        self.notice = None;
    }

    /// Open the Proton pane for a list-row reconnect/unlock. A list row only has
    /// the summary, but that is enough to build the interactive form: the
    /// provider returns the authoritative account candidate on completion. The
    /// form must exist before the first challenge arrives, otherwise the prompt
    /// has nowhere to render.
    pub fn start_proton_reconnect(&mut self, account: &AccountSummary) {
        let mut form = AccountForm::proton(account.email.clone());
        form.editing = Some(account.id.clone());
        form.label = account.label.clone();
        form.proton_contacts = account.contact_sources.iter().any(|source| {
            source.source.as_str() == pige_core::account::PROTON_CONTACTS_SOURCE_ID
                && source.enabled
        });
        form.busy = true;
        self.form = Some(form);
        self.confirm_remove = None;
        self.notice = None;
    }

    pub fn close_form(&mut self) {
        self.form = None;
    }
}

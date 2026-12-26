//! Account onboarding: the account list and the add/edit form.
//!
//! The screen is pure state and layout. Network work (validation, the test
//! connection, save, sync, and removal) runs through `Task::perform` in
//! `update`, so the iced UI thread never waits on DNS, TLS, or SQLite.

mod form;
mod form_view;
mod list;
mod state;
pub use form::*;
pub use form_view::*;
pub use list::*;
pub use state::*;

#[cfg(test)]
mod tests;

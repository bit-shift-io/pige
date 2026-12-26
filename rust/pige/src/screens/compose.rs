//! Compose, reply, and forward.
//!
//! The screen is pure state and layout; sending, saving, and discarding all run
//! through `Task::perform` in `update`. v1 is deliberately plain text only.

mod addresses;
mod state;
mod view;
pub use addresses::*;
pub use state::*;
pub use view::*;

#[cfg(test)]
mod tests;

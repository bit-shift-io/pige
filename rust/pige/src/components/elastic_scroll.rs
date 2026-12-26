//! Shared touch overscroll feedback: a small resisted bounce plus row spread.
//!
//! Iced remains the owner of logical scrolling: the wrapper only observes the
//! direct child scroller and never adds scrollable extent. Displacement is
//! visual, so accessibility offsets, scrollbars and layout stay unchanged.
//!
//! Copied from qlaunch's `elastic_scroll.rs` (bitshift, MIT). The launcher's
//! settings-driven feature switch is kept; pige can enable it once the message
//! list lands.

mod physics;
mod widgets;
mod wrapper;
pub(crate) use physics::*;
pub(crate) use widgets::*;
pub(crate) use wrapper::*;

#[cfg(test)]
mod tests;

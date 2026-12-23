//! Ratatui user interface for Konsol.
//!
//! The crate is a pure renderer: [`draw`] takes a [`ScreenModel`] built by the
//! application and returns [`UiHits`] describing what the user can click.

pub mod color;
pub mod depth;
pub mod editor;
pub mod model;
pub mod palette;
pub mod panel_lines;
pub mod render;
pub mod settings;
pub mod terminal;
pub mod text;
pub mod theme;
pub mod transcript;
pub mod update;

pub use model::*;
pub use render::draw;
pub use theme::Theme;
pub use transcript::Transcript;

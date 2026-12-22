//! Lightweight ANSI terminal backend and raw-mode RAII guard for Ratatui on NaOS and Linux.

pub mod backend;
pub mod input;
pub mod terminal;

pub use backend::{AnsiBackend, TerminalCapabilities};
pub use input::{KeyEvent, KeyParser};
pub use terminal::TerminalGuard;

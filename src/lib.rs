//! rexa: attach an ordinary terminal, such as Ghostty, to a block in a
//! Rex session, the way `tmux attach` does for tmux.
//!
//! The binary is a thin wrapper around [`attach::run`]; the modules are a
//! library so the integration tests can drive them against a fake server.

pub mod attach;
pub mod cli;
pub mod complete;
pub mod control;
pub mod data;
pub mod hosts;
pub mod keys;
pub mod link;
pub mod target;
pub mod tty;
mod ws;

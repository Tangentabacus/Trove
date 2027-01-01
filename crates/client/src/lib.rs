//! Everything on a computer that syncs, except the window (docs/client.md).
//!
//! `trove-engine` is this library with a command line. The window and other programs talk to it through
//! [`control`].

pub mod away;
pub mod checkup;
pub mod chip;
pub mod cloud;
pub mod config;
pub mod control;
pub mod demand;
pub mod disk;
pub mod engine;
#[cfg(windows)]
mod explorer;
pub mod folder;
pub mod health;
#[cfg(windows)]
pub mod menu;
pub mod net;
pub mod pairing;
pub mod shared;
pub mod store;
pub mod system;
pub mod transfer;
pub mod trust;
pub mod update;
pub mod versions;
pub mod watch;

pub use trove_engine::{Error, Result};

pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Locks, also after a panic elsewhere: everything behind these locks is valid at any time.
pub fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

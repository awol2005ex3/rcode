//! Persistence and the wire protocol: config/session SQLite stores, the event
//! bus, and the shared protocol types referenced across the crate.

pub mod events;
pub mod protocol;
pub mod search;
pub mod store;

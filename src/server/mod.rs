//! HTTP + SSE surface, authentication, and frontend plugin discovery.
//!
//! Baked-in web assets are served from here; see `api.rs` for the asset
//! versioning scheme and the flat public URL routes.

pub mod api;
pub mod auth;
pub mod plugins;

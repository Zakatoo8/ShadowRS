//! ShadowRS core library crate.
//!
//! Exposes pure and platform modules cleanly for both the `shadowrs` binary and unit/integration tests.

pub mod capture;
pub mod clips;
pub mod clock;
pub mod config;
pub mod encode;
pub mod engine;
pub mod logging;
pub mod platform;
pub mod player;
pub mod ring_buffer;
pub mod ui;

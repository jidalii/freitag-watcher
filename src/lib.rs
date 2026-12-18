//! Watch FREITAG's store for newly delivered one-off bags.
//!
//! ```text
//! config ─▶ cli ─▶ watch (schedule, quick/full scans, notify) ─▶ scrape (store API)
//!                    │                                          
//!                    └──▶ store (SQLite) ◀── web (dashboard + JSON API)
//! ```

pub mod cli;
pub mod config;
mod log;
pub mod model;
pub mod scrape;
pub mod store;
pub mod watch;
pub mod web;

//! `farm-cli`: headless relay client for remote-farm hardware validation.
//!
//! Claims a host-issued pairing code against `farm-relay`, performs the
//! browser-side handshake, decrypts the device stream, and prints a summary.
//! It is the Rust replacement for the removed `scripts/remote-node-client.mjs`
//! (no JavaScript needed on a validation machine).

pub mod args;
pub mod client;

pub use args::{ArgsError, Command, HELP, RunArgs, parse_args};
pub use client::{Scope, SessionConfig, SessionStats, SessionSummary, run_session, summary_line};

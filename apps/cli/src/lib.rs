//! Reusable Ronin client runtime shared by terminal and desktop frontends.
//!
//! UI-independent API transport, authentication, configuration, context,
//! permissions, session persistence, and agent orchestration live here. The
//! `ronin` binary is only argument parsing and terminal presentation.

// Project rule: every `Option`/`Result` is handled with explicit `match` /
// `if let`; the `?` operator and `unwrap*`/`expect*` helpers are not used.
// These lints only ever suggest those forbidden forms.
#![allow(
    clippy::question_mark,
    clippy::manual_unwrap_or,
    clippy::manual_unwrap_or_default
)]

pub mod auth;
pub mod client;
pub mod config;
pub mod context;
pub mod harness;
pub mod permissions;
pub mod run;
pub mod storage;
#[cfg(feature = "cli-ui")]
pub mod terminal;
#[cfg(feature = "cli-ui")]
pub mod tui;
pub mod update;

#[cfg(test)]
mod compat_tests;

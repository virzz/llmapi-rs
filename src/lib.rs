//! @about: LLM API protocol conversion proxy

#![forbid(unsafe_code)]

pub mod adapters;
pub mod auth;
mod cli;
mod codex;
pub mod config;
#[cfg(any(target_os = "macos", target_os = "linux"))]
pub mod daemon;
mod discovery;
pub mod lb;
pub mod model;
mod models;
mod openrouter;
pub mod protocol;
pub mod proxy;
mod redact;
pub mod server;
mod usage;

pub use cli::Cmd;
#[cfg(test)]
pub(crate) use cli::Command;

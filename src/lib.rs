//! Koda Relay • Windows desktop, local transport and MCP interface.
#![cfg_attr(not(windows), allow(dead_code))]
#[cfg(not(windows))]
compile_error!("Koda Relay currently supports Windows x64.");
pub mod cli;
pub mod config;
pub mod magpie;
pub mod mcp;
#[cfg(feature = "panel")]
pub mod panel;
pub mod task;
pub mod web;

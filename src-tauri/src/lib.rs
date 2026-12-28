//! EB MCP: e-Boekhouden as an MCP server. The core (sign-in, the e-Boekhouden API, the MCP tools, the approval
//! queue and the request log) needs no window. The menu-bar app (`app`, the default feature) puts Tauri around
//! it; `eb-mcp-server` (`server.rs`) runs the same core headless, behind an MCP gateway.

// Without the app, parts the windows use (the sign-in's two-step code, exports, the client configs) stay unused.
#![cfg_attr(not(feature = "app"), allow(dead_code))]

mod accounts;
mod approvals;
mod creds;
mod ebapi;
mod hub;
mod lenient;
mod logstore;
mod mcp;
mod reqlog;
mod secrets;
mod settings;
mod signin;
mod stand;
mod state;
mod statement;
mod tools;
mod upload;
mod write;

#[cfg(feature = "app")]
mod app;
#[cfg(feature = "app")]
mod connect;
#[cfg(feature = "app")]
mod glass;
#[cfg(feature = "app")]
mod tray;
#[cfg(feature = "app")]
mod updates;

pub mod server;

#[cfg(feature = "app")]
pub use app::run;

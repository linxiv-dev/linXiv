//! Tauri shell of the linXiv desktop app: the invoke-command layer over
//! `linxiv-server`, the `linxiv://` protocol handler, and the CLI/MCP-integration commands.

pub mod commands;
pub mod integrations;
pub mod protocol;
pub mod remote_backend;

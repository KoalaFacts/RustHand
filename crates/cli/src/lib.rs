//! Everything around the runtime: settings, sessions on disk, the command line and the interfaces.
//! A pure Rust port of microsoft/FreeHand's `src/freehand/`. See PLAN.md.

pub mod acp;
pub mod acp_mcp;
pub mod agentcli;
pub mod assets;
pub mod budget;
pub mod check;
pub mod cli;
pub mod clipboard;
pub mod commands;
pub mod connections;
pub mod context;
pub mod control;
pub mod export;
pub mod gitflow;
pub mod gitrun;
pub mod headless;
pub mod hooks;
pub mod inputs;
pub mod limits;
pub mod manage;
pub mod mcp;
pub mod mcpcommands;
pub mod modelicons;
pub mod modelmetadata;
pub mod services;
pub mod session;
pub mod settings;
pub mod snapshots;
pub mod stats;
pub mod suggestions;
pub mod terminal;
pub mod titles;
pub mod ui;
pub mod usercommands;

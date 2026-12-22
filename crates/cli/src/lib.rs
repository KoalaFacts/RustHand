//! Everything around the runtime: settings, sessions on disk, the command line and the interfaces.
//! A pure Rust port of microsoft/FreeHand's `src/freehand/`. See PLAN.md.

pub mod assets;
pub mod cli;
pub mod commands;
pub mod connections;
pub mod context;
pub mod headless;
pub mod hooks;
pub mod modelmetadata;
pub mod services;
pub mod session;
pub mod settings;
pub mod terminal;
pub mod usercommands;

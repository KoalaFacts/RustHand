//! RustHand runtime: the agent loop and model providers.
//! A pure Rust port of `src/freehand/runtime/` from microsoft/FreeHand. See PLAN.md.

pub mod agent;
pub mod auth;
mod bash;
pub mod brand;
mod call;
pub mod calltrace;
pub mod compaction;
pub mod control;
pub mod errors;
pub mod google;
pub mod http;
pub mod images;
pub mod link;
mod login;
pub mod net;
pub mod pricing;
pub mod proc;
pub mod progress;
pub mod providers;
pub mod pyjson;
pub mod shell;
pub mod shellenv;
pub mod sse;
pub mod tools;
pub mod turn;
pub mod util;
pub mod wsclient;

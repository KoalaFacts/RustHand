//! RustHand runtime: the agent loop and model providers.
//! A pure Rust port of `src/freehand/runtime/` from microsoft/FreeHand. See PLAN.md.

pub mod auth;
pub mod brand;
pub mod calltrace;
pub mod errors;
pub mod google;
pub mod http;
pub mod images;
pub mod net;
pub mod pricing;
pub mod proc;
pub mod progress;
pub mod providers;
pub mod pyjson;
pub mod shellenv;
pub mod sse;
pub mod tools;
pub mod util;
pub mod wsclient;

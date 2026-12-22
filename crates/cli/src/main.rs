//! RustHand command line. A pure Rust port of microsoft/FreeHand's `freehand` command. See PLAN.md.

#[allow(dead_code)] // used from Phase 4 on
mod assets;

fn main() {
    println!("rusthand {} (port in progress, see PLAN.md)", env!("CARGO_PKG_VERSION"));
}

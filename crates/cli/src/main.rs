//! RustHand command line. A pure Rust port of microsoft/FreeHand's `freehand` command. See PLAN.md.

fn main() {
    println!(
        "rusthand {} (port in progress, see PLAN.md)",
        env!("CARGO_PKG_VERSION")
    );
}

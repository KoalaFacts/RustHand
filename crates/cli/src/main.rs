//! RustHand's command line. A pure Rust port of microsoft/FreeHand's `freehand` command. See PLAN.md.

fn main() {
    std::process::exit(rusthand_app::cli::main());
}

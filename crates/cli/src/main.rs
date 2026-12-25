//! RustHand's command line. A pure Rust port of microsoft/FreeHand's `freehand` command. See PLAN.md.

fn main() {
    rusthand_runtime::proc::exit(rusthand_app::cli::main());
}

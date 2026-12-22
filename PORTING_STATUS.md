# RustHand porting status

Plan: see PLAN.md (phases, layout, decisions, per-run protocol).
Upstream: https://github.com/microsoft/FreeHand pinned at 5b1136d2f0372bd68d44023bda549e4a83017723 (0.1.4)

## Current phase
Phase 0: foundations

## Done
- Workspace skeleton: crates/runtime (rusthand-runtime), crates/cli (rusthand); builds clean
- LICENSE with upstream MIT notice
- PLAN.md
- Rust 1.97.0 toolchain for the Linux VM bundled in .toolchain/ (not committed)
- Upstream assets in crates/cli/assets, embedded by assets.rs and checked against upstream by SHA-256

## Next (first unticked box in PLAN.md section 5)
- Phase 0: `util.rs`, `pricing.rs`, `tools.rs` with unit tests; `assets` byte-compared against upstream in a test

## Open issues
- The windows-gnu and wasm32 targets cannot be installed in the VM (static.rust-lang.org is blocked), so Windows code
  is not compile-checked by the runs. The owner can run `cargo test` natively on Windows.

## Run log
- 2026-12-22: restarted from Phase 0 on a new computer; the previous computer's copy is retired. Plan and skeleton
  rebuilt from the original planning conversation.
- 2026-12-22: Copy `prompt.md`: done.

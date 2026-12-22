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
- runtime: util, pricing, tools, images, brand (names and data directory), pyjson (JSON text exactly as Python writes it: use it for everything sent, stored or hashed)

## Next (first unticked box in PLAN.md section 5)
- Phase 0: Add `rust-toolchain.toml` (with targets `x86_64-pc-windows-gnu`, `x86_64-pc-windows-msvc`), `rustfmt.toml` (120 columns), clippy config, `.gitattributes` (LF in the repo), and a GitHub Actions workflow with a Windows, Linux and macOS matrix, ready for when the repository is pushed

## Open issues
- The windows-gnu and wasm32 targets cannot be installed in the VM (static.rust-lang.org is blocked), so Windows code
  is not compile-checked by the runs. The owner can run `cargo test` natively on Windows.

## Run log
- 2026-12-22: restarted from Phase 0 on a new computer; the previous computer's copy is retired. Plan and skeleton
  rebuilt from the original planning conversation.
- 2026-12-22: Copy `prompt.md`: done.
- 2026-12-22: `util.rs`, `pricing.rs`, `tools.rs`: done.

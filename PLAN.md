# RustHand porting plan

A pure Rust rewrite of [microsoft/FreeHand](https://github.com/microsoft/FreeHand), an agent harness that gives the
model one `bash` tool and control over its own context.

- Upstream pinned at: `5b1136d2f0372bd68d44023bda549e4a83017723` (version 0.1.4, 2026-12-09)
- Home: https://github.com/KoalaFacts/RustHand (public). The working copy is a folder on the owner's Windows computer.
  Work is pushed and merged as it goes (owner, 2026-12-22): see the per-run protocol.
- Binary: `rusthand`. Licence: MIT, upstream copyright notice kept in `LICENSE`.

## 1. What upstream is

| Part | Path | Size | Port? |
|---|---|---|---|
| Runtime: agent loop, providers, auth, compaction | `src/freehand/runtime/` | ~5,200 lines Python, stdlib only | Yes, first |
| Session, config, limits, metering, export, snapshots | `src/freehand/*.py` | ~4,000 lines | Yes |
| CLI and subcommands | `cli.py` | ~1,400 lines | Yes |
| Interactive terminal UI | `ui.py`, `tui.py`, `style.py`, `inputs.py` | ~5,700 lines | Yes |
| MCP client, ACP agent | `mcp.py`, `acp.py`, `acp_mcp.py` | ~1,300 lines | Yes |
| Web server and control plane | `server.py`, `control.py`, `workbench.py`, `daemon.py` | ~3,400 lines | Yes |
| Browser front end | `web/*.js, *.css` | ~15,600 lines JavaScript | Rewrite in Rust (WebAssembly UI), CSS kept |
| Desktop app | `desktop/` (Electron) | ~950 lines JavaScript | Rewrite in Rust (Tauri 2) |
| Dev scripts and CI helpers | `scripts/*.py`, `.github/scripts/*.py`, `install.sh` | Python, shell | Rewrite as a Rust `xtask` |
| Tests | `tests/` | ~33,000 lines Python | Port the offline behaviour tests per module |

Total to port: about 21,700 lines of Python plus about 16,500 lines of JavaScript. **The end product contains no
Python and no hand-written JavaScript: the agent, the CLI, the web interface and the desktop app are all Rust.**

## 2. Goals and rules

1. **Behaviour parity** with upstream 0.1.4: same system prompt text, same tool description, same transcript and
   config file formats, same status line, same CLI flags. What the model sees must be byte-identical.
2. **Pure Rust**: no Python anywhere (runtime, tooling, tests or build scripts), no hand-written JavaScript, no FFI,
   no C or C++ libraries, no OpenSSL. Pure-Rust crates only. The only non-Rust code allowed is CSS, HTML shells,
   and the small JavaScript glue that Rust WebAssembly toolchains generate. Calling the operating system through
   `windows-sys` or `rustix` is allowed: those are the OS's own APIs, not C libraries we ship.
3. **Windows, Linux and macOS are all first-class from day one.** Native Windows is required, not a later port: every
   box must build and pass clippy for Windows as well as Linux, and nothing may assume a Unix path, shell or signal.
4. **Keep upstream's design rule**: nothing decides for the model. No plan mode, todo tool, sub-agent tool,
   automatic compaction or approval prompt.
5. **Tests never call a real model API.** Providers are tested against a local fake HTTP server.
6. Every run leaves `cargo build`, `cargo test` and `cargo clippy --all-targets -- -D warnings` green, and
   `cargo clippy --target x86_64-pc-windows-gnu -- -D warnings` green whenever that target can be installed.
7. No credentials or token contents in logs, transcripts, fixtures or this repository.

## 3. Decisions (defaults chosen; the owner may change any of them by editing this section)

| # | Decision | Default | Why |
|---|---|---|---|
| D1 | Data directory | `~/.rusthand`, same file layout as `~/.freehand` | Does not clobber an upstream install; sessions can be copied across |
| D2 | Concurrency | Blocking I/O and threads, no async runtime | Mirrors upstream's threaded design; smaller dependency tree |
| D3 | HTTP and TLS | `ureq` with `rustls` | No OpenSSL. Note: rustls' default crypto backend contains assembly and some C; if strict purity matters, switch to the RustCrypto provider |
| D4 | Anthropic provider | Hand-written HTTP + SSE client | Upstream uses the Python SDK; there is no official Rust SDK to depend on |
| D5 | Copilot provider | Implement its HTTP protocol directly in Rust, in the last phase | Upstream uses a Python-only SDK |
| D6 | Web front end | Rewrite in Rust with Leptos, compiled to WebAssembly; reuse upstream's CSS | No hand-written JavaScript; the same UI crate is used by the web server and the desktop app |
| D7 | Desktop app | Rewrite with Tauri 2, loading the Leptos UI; Tauri plugins for updates, notifications and tray | Replaces Electron with a Rust shell. Note: Tauri draws with the operating system's web view (WebView2 on Windows), which is a system component, not code we ship |
| D8 | Terminal UI | `crossterm` + `reedline` for input, own renderer for Markdown | Closest pure-Rust match for prompt_toolkit + rich |
| D9 | JSON model | `serde_json::Value` at provider boundaries, typed structs for config/meta/transcript | Upstream passes provider payloads through untyped; typing them fully risks dropping unknown fields |
| D10 | Platforms | Windows, Linux and macOS, all first-class from Phase 0 | Native Windows is a hard requirement; upstream has none yet, so this is new work, not a port |
| D11 | Dev tooling | `cargo xtask` crate replaces `scripts/*.py`, `.github/scripts/*.py` and `install.sh` | No Python in the repository |
| D12 | WebAssembly build | `trunk` builds the UI; `rusthand` embeds the built files with `include_bytes!` | One binary serves the web interface with no separate install |
| D13 | The `bash` tool on Windows | The tool keeps its name and its exact description. On Windows it runs Git for Windows' `bash.exe` (found on PATH, then under Program Files); `rusthand doctor` says which bash is used and how to install one. On every platform a command gets what `bash -lc` gives. The first runs that way; when it has ended, the login shell's state is read in the background (`login.rs`), and later commands start without the profile and are given it. A changed profile file, folder or environment, or a state that does not come back exactly, means the login shell again. The state stays in memory and in the environment, never in a file or on a command line | The model must see the same tool everywhere; Git Bash is what Windows developers already have, but its profile takes seconds |
| D14 | Process control | Unix: process groups and signals via `rustix`. Windows: Job Objects and `CTRL_BREAK` via `windows-sys`. One `proc` module hides the difference | Cancelling a command must kill its whole tree on every platform |
| D15 | Paths and files | `std::path` everywhere, never string joins with `/`; data directory from `dirs` (`%USERPROFILE%\.rusthand` on Windows); atomic writes that work on Windows (write then `ReplaceFileW` semantics via `std::fs::rename`) | Windows path and file-locking rules differ from Unix |
| D16 | Agent programs as connections (not upstream; owner, 2026-12-22) | `claude-code`, `codex` and `antigravity` are values of `provider`. RustHand runs the unmodified program (`agentcli/`), which keeps its own sign-in, prompt, tools and permissions; its credentials are never read and no flag that skips approvals or the sandbox is passed | Each runs its own agent loop, so it is not a `Provider`; the session, journal and exports are RustHand's. `-p` and the interactive session both use it; a message typed while the program works is the next turn, since it cannot be steered |

## 4. Workspace layout

```
Cargo.toml                 workspace
crates/runtime/            rusthand-runtime: agent loop + providers (minimal deps)
  src/lib.rs
  src/util.rs              now, sha, read_json, write_json, truncate_middle
  src/pricing.rs           price table, cached_pricing, base_model
  src/tools.rs             tool_specs, invalid_arguments
  src/images.rs            image_part, image_size, image_mime, strip_image_parts
  src/errors.rs            ModelError, Cancelled, SessionBusy, retry and network classification
  src/sse.rs               iter_sse, read_stream
  src/wsclient.rs          WebSocket client
  src/shellenv.rs
  src/shell.rs, login.rs   finding bash and starting a command with it; what the login shell gives, kept (D13)
  src/proc.rs              process trees on Unix and Windows (D14)
  src/progress.rs
  src/calltrace.rs
  src/auth.rs              API keys, ChatGPT sign-in, token refresh
  src/providers/           mod.rs (get, convert), responses.rs, chat.rs, anthropic.rs, convert.rs, copilot.rs
  src/compaction.rs
  src/agent.rs             Agent: config, transcript sync, call_model, tool_bash, run_turn
  tests/                   fake provider server + ported tests
crates/cli/                rusthand: everything outside the runtime
  src/main.rs              argument parsing and subcommands
  src/session.rs, limits.rs, meter.rs, stats.rs, export.rs, snapshots.rs, gitflow.rs, hooks.rs,
      connections.rs, usercommands.rs, suggestions.rs, modelmetadata.rs, modelicons.rs
  src/ui/                  repl.rs, tui.rs, style.rs, inputs.rs, theme.rs
  src/mcp.rs, acp.rs, acp_mcp.rs
  src/web/                 server.rs, control.rs, workbench.rs, daemon.rs, terminals.rs
  assets/                  prompt.md, model-metadata.json, model-icons.json
crates/ui/                 rusthand-ui: Leptos app (chat, timeline, panels, workbench, terminal, file icons, i18n)
  index.html, style/       CSS carried over from upstream web/
crates/desktop/            rusthand-desktop: Tauri 2 shell around rusthand-ui and the local server
xtask/                     model metadata and icon sync, CI sharding, PR hygiene, release and install
.toolchain/                Rust for the Linux VM used by scheduled runs; never committed
```

## 5. Phases

Tick each box here when it is done, and record it in `PORTING_STATUS.md`. A run completes as many boxes as fit in
about 3 hours.

### Phase 0: foundations
- [x] Copy `prompt.md`, `model-metadata.json`, `model-icons.json` and their licence files into `crates/cli/assets/`
- [x] `util.rs`, `pricing.rs`, `tools.rs` with unit tests; `assets` byte-compared against upstream in a test
- [x] Add `rust-toolchain.toml` (with targets `x86_64-pc-windows-gnu`, `x86_64-pc-windows-msvc`), `rustfmt.toml`
      (120 columns), clippy config, `.gitattributes` (LF in the repo), and a GitHub Actions workflow with a
      Windows, Linux and macOS matrix, ready for when the repository is pushed

### Phase 1: runtime leaves
- [x] `errors.rs`, `images.rs`, `shellenv.rs` (Windows environment as well), `progress.rs`, and `proc.rs` (D14)
- [x] `sse.rs` and `calltrace.rs`, with tests ported from `test_calltrace.py`
- [x] `wsclient.rs`, tested against a local fake WebSocket server (port of `fake_ws.py`)

### Phase 2: auth and providers
- [x] Test harness: fake provider HTTP server (port of `fakes.py`, `fake_providers.py`)
- [x] `auth.rs`: key storage, `auth.json` format, token refresh (`test_auth.py`)
- [x] `providers/responses.rs` (OpenAI Responses API, HTTP and WebSocket)
- [x] `providers/chat.rs` (Chat Completions and compatible gateways, reasoning and effort mapping)
- [x] `providers/anthropic.rs` (Messages API, streaming, cache points; Bedrock, Vertex, Azure deployments)
- [x] `providers/convert.rs`: transcript conversion between the three wire formats, round-trip tests

### Phase 3: agent loop
- [x] `Agent` state: config, prompt loading, journal, meta, transcript save and "edited by the model" reload
- [x] `tool_bash`: locating bash (D13), process trees, timeouts, output truncation to file, cancellation
- [x] `call_model`: retries, fallbacks, refusal handling, accounting, status line
- [x] `compaction.rs` and `run_turn`/`run`; end-to-end test: scripted fake model completes a task with bash

**Milestone M1: `rusthand -p "task"` runs a full non-interactive session against a real provider.**

### Phase 4: CLI and sessions
- [x] `session.rs`: session directory, context block, AGENTS.md loading, skills listing
- [x] `main.rs`: `-p`, `--json`, `-c`, `--resume`; subcommands `login`, `logout`, `status`, `models`, `skills`, `trust`,
      `doctor` (reports bash, terminal and path setup on Windows); `hooks.rs`, `usercommands.rs`
- [x] `check`: live check of a provider with a tiny agent run (tested against the scripted services)
- [x] `sessions`, `trace`, `export` (with a session's automatic title and its Markdown export), `gc`, `stats`, `limits`
- [x] `snapshots.rs`: a checkpoint before every turn, `/undo` and rewind
- [x] `gitflow.rs`, the rest of `connections.rs` (adding, editing and removing connections)
- [x] `modelicons.rs`, `suggestions.rs`

### Phase 5: interactive terminal UI
- [x] `inputs.rs`: `@file` and command completion, history, images named in a message or on the clipboard, `!command`
- [x] Line editor: keys, paste, attached images, the completion menu (`tui.InputArea`, `ui.py`)
- [x] Renderer: the context bar and its animation (`meter.py`), Markdown, diffs, tool output folding, themes (`style.py`, `terminal_theme.py`)
- [x] REPL loop: steering, queueing, interrupt, resume (`ui.py`; split as needed)
- [x] Full-screen mode (`tui.py`), tested with a pseudo-terminal driver (port of `pty_driver.py`; ConPTY on Windows
      via `portable-pty`)

**Milestone M2: `rusthand` is usable day to day in a terminal.**

### Phase 6: MCP and ACP
- [x] `mcp.rs`: stdio and HTTP/SSE transports, `mcp list/add/remove/tools/call`, daemon
- [x] `acp.rs`: ACP v1 agent over stdio
- [x] `acp_mcp.rs` bridge

### Phase 7: web interface, server side
- [ ] `server.rs`: local HTTP server, auth token, static assets, event stream
- [x] `control.rs`, second part: queueing and steering, settings, undo, rewind, branch, `!command` (its history and turns
      came with `acp.rs`)
- [x] `control.rs`, third part: the state an interface shows, event numbers and replay, next-question suggestions, the
      context view, following a turn of another process
- [ ] `workbench.rs`, `terminals.rs`, `html_preview.rs`, `daemon.rs`
- [ ] API contract document: every route and event the upstream JavaScript uses, with Rust types shared by server and UI

### Phase 8: web interface in Rust
- [ ] `crates/ui` scaffold: Leptos + trunk, CSS from upstream, served by `rusthand web`
- [ ] State and event stream client (`state.js`, `auth.js`)
- [ ] Markdown rendering (`md.js`) and syntax highlighting
- [ ] Chat view and composer (`app.js`, part 1)
- [ ] Session list, settings, model picker (`app.js`, part 2)
- [ ] Timeline (`timeline.js`)
- [ ] Panels (`panels.js`) and file icons (`file-icons.js`)
- [ ] Workbench (`workbench.js`)
- [ ] Terminal pane (`terminal.js`): a Rust terminal emulator rendered in the UI
- [ ] Splash, welcome, pen, suggestions, i18n; browser smoke test with a headless browser driven from Rust

**Milestone M3: `rusthand web` works with no JavaScript written by hand.**

### Phase 9: desktop app
- [ ] `crates/desktop`: Tauri 2 shell that starts the local server and opens the UI
- [ ] Notifications and notice sound, tray, single instance, recovery window
- [ ] Updates (Tauri updater) and release packaging: Windows installer (MSI and NSIS), macOS, Linux
- [ ] Desktop-only behaviour from upstream: attachments, "no project" mode, service status

**Milestone M4: desktop app replaces the Electron one.**

### Phase 10: finish
- [ ] Copilot provider, `integrations/harbor`
- [ ] `xtask`: model metadata and icon sync, CI sharding, PR hygiene, release
- [ ] README, docs port, install script, GitHub Actions CI (build, test, clippy, fmt on Linux, macOS, Windows)
- [ ] Parity audit: run upstream and RustHand against the same scripted fake provider and diff the requests sent,
      transcripts written and status lines

**Milestone M5: 0.1.4 parity, tagged `v0.1.4-rs.1`.**

### Checked on a real Windows machine
- [x] `tool_bash` on Windows: the whole test suite with Git for Windows (2026-12-22, 215 tests)
- [x] The interactive terminal in ConPTY (`--test terminal`), and a turn and a follow-up with each agent program
      (2026-12-25)

## 6. Testing strategy

- **Unit tests** beside each module, ported from the matching upstream `tests/test_*.py`.
- **Fake provider server** in `crates/runtime/tests/common/`: scripts model replies over real HTTP and WebSocket.
- **Golden files**: request bodies sent to each provider, captured from upstream once and committed under
  `tests/golden/`, compared byte for byte after JSON normalisation.
- **Pseudo-terminal tests** for the REPL.
- **UI tests**: component tests with `wasm-bindgen-test`; end-to-end browser tests driven from Rust (`fantoccini`
  against a headless browser) replace upstream's Python browser tests.
- **Desktop tests**: Tauri's mock runtime for commands and events.

## 7. Risks

| Risk | Mitigation |
|---|---|
| Upstream moves fast (alpha, daily commits) | Stay pinned to the commit above until M5; then diff upstream and port the delta |
| `ui.py` is 3,300 lines tightly bound to prompt_toolkit | Port behaviour from the pty tests, not line by line |
| The web UI is 15,600 lines of JavaScript and the largest single piece | API contract first (Phase 7), then one screen at a time |
| The terminal pane needs a terminal emulator | Use a pure-Rust VT parser (`vte`) and render cells in Leptos |
| Provider quirks (gateways, effort mapping, cache markers) are easy to get subtly wrong | Golden request bodies from upstream |
| ChatGPT sign-in flow depends on undocumented endpoints | Port as is, mark experimental, API keys first |
| Runs build in a Linux VM that cannot download the Windows or wasm32 targets | Keep code Windows-correct by construction; the owner runs `cargo test` on Windows; the CI matrix covers it once the repository is on GitHub |
| Runs need the computer on, online and the Claude desktop app open | A missed run is skipped; the next one continues from `PORTING_STATUS.md` |
| Runs have no memory | `PORTING_STATUS.md` is the only state; every run reads it first and updates it last |

## 8. Per-run protocol

1. Read `PLAN.md` and `PORTING_STATUS.md`. Take the first unticked box.
2. Check out upstream at the pinned commit. Read the source module and its tests fully before writing Rust.
3. Port the code, then the tests. Keep function names close to upstream so the two can be compared.
4. `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo build`, `cargo test`, plus the Windows clippy check
   when the target is available.
5. Tick the box, add a dated line to the run log, note anything left unfinished under "Open issues", and commit.
6. Work on a branch per box, never on `main`: push it, open a pull request, and merge it (squash) only when every CI job
   has passed, on Windows, Linux and macOS. Fix a red one on the same branch. Then update the local `main` and go on.
   Nothing is ever force-pushed. The repository is public: no names, paths or other details of the owner's computer.
7. Repeat with the next box until about 2 hours 45 minutes have passed. Never leave the tree red; if a box is too big,
   split it in this file and finish the first half.

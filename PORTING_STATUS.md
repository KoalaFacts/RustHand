# RustHand porting status

Plan: see PLAN.md (phases, layout, decisions, per-run protocol).
Upstream: https://github.com/microsoft/FreeHand pinned at 5b1136d2f0372bd68d44023bda549e4a83017723 (0.1.4)

## Current phase
Phase 7: web interface, server side

## Done
- Workspace skeleton: crates/runtime (rusthand-runtime), crates/cli (rusthand); builds clean
- LICENSE with upstream MIT notice
- PLAN.md
- Rust 1.97.0 toolchain for the Linux VM bundled in .toolchain/ (not committed)
- Upstream assets in crates/cli/assets, embedded by assets.rs and checked against upstream by SHA-256
- runtime: util, pricing, tools, images, brand (names and data directory), pyjson (JSON text exactly as Python writes it: use it for everything sent, stored or hashed)
- rust-toolchain, rustfmt, clippy, .gitattributes, GitHub Actions workflow (Windows, Linux, macOS)
- runtime: errors (CallError, ModelError, network sorting, retry-after), shellenv, progress, proc (process trees: Unix sessions, Windows Job Objects)
- runtime: sse (events, Responses stream assembly, whole-reply check), calltrace (upstream file format; hashes checked against upstream)
- runtime: net (TLS trust, proxies, Abort to cut a call from another thread), http (ureq wrapper), wsclient (frames, proxies, TLS in TLS)
- tests/common: scripted Responses (HTTP and WebSocket), Messages, Chat Completions and sign-in services
- runtime: auth (ChatGPT sign-in, refresh, API keys), google (Vertex AI: user, service account and metadata-server credentials read directly, no Google library)
- providers: Responses over HTTP and WebSocket with mid-turn steering
- providers: Chat Completions, with vendor reasoning, effort, image, Mistral and OpenRouter rules
- providers: Claude Messages API and Vertex AI (own streaming client; wire format checked against the Python SDK). Bedrock and Azure need nothing of their own here: they are addresses and keys, set by `login` in Phase 4
- providers: transcript conversion; tests/golden/providers.json holds 299 cases generated from upstream
- runtime `agent`, `control`, `link`: agent state, settings, transcript, meta
- runtime `shell`, `bash`: finding bash, running commands 
- runtime `login` (not upstream, D13): the profile is run for the first command and when something it depends on
  changed, not for every command
- runtime `call`: retries, fallbacks, refusals, accounting
- runtime `compaction`, `turn`: the whole loop, with a scripted model
- cli (library `rusthand_app`): settings, services, connections (switching only), modelmetadata, context, session; tests/golden/settings.json comes from upstream
- the `rusthand` program: `-p` (text and `--json`), `-c`, `--resume`, login/logout/status/models/skills/trust/doctor; hooks, usercommands
- `check`: model list, a tiny agent run, reasoning round trip (the last only with a ChatGPT sign-in, so not yet tried live)
- `sessions`, `trace`, `stats`, `gc`; export (timeline, Markdown, HTML), automatic titles, `limits` (used by the web interface later); compared with upstream in tests/golden/export.json
- `snapshots`, `gitrun`: checkpoints, undo, rewind around the person's own edits; files come back byte for byte whatever autocrlf or .gitattributes say; git never writes to the project (GIT_OPTIONAL_LOCKS=0)
- `gitflow` (commit, push, pull request page, worktrees, merge back), `connections` (add, edit, remove, models, picker)
- `modelicons` (checked against upstream for 580 names), `suggestions`. Rebuilding model-icons.json from its sources belongs to xtask (Phase 10)
- `inputs` (completion, history, images named in a message, `!command`) and `clipboard` (PNG or bitmap on Windows, osascript, wl-paste, xclip). Reading a real clipboard has not been tried on any system; only the bitmap conversion is tested
- `ui/`: `text` (styled cells), `palette`, `buffer` (the text typed; placeholders stay whole), `vi`, `attachments`, `editor`, `meter` (the context bar and its slam), `slash` (the commands), `area` (the input, menu, shortcuts, footer: keys in, `Act` and rows out, no terminal)
- `ui/`: `rich` (text by role, wrapped and drawn anew), `syntax`, `markdown`, `phrases`, `log` (what was printed, scrolling, search, selection), `render` (what the agent does; the activity line; replay), `changes` (the /diff view), `keys` (what a Unix terminal sends), `theme` (dark, light, or as the terminal is)
- `ui/repl` (one thread owns the screen; keys, the agent and questions come to it as messages), `turn` (a turn in its own thread), `ask` (pickers, a line, waiting), `actions` (slash commands), `signin`, `back` (undo, rewind); tests/repl.rs drives it through a fake screen
- `ui/screen`: the terminal (raw mode, alternate screen, colours, mouse, keyboard thread, lending it to an editor); tests/terminal.rs runs the program in a pseudo-terminal. `rusthand` alone now starts a session
- `mcp` (stdio, HTTP and event streams, a server kept running across calls), `mcpcommands` (`rusthand mcp ...`), `/mcp`; the first message names the servers; `proc::spawn_detached`
- `acp` (`rusthand acp`: JSON-RPC over standard input and output, sessions, prompts, cancel, load with replay) and the first half of `control` (a session driven by a program: `history`, turns, events); `ui/turn` is shared with the terminal
- `acp_mcp` (the MCP servers an ACP client supplies: checked, reached from bash through the `acp` process, cut by a cancellation, gone with the client). Phase 6 is complete; ACP has only been tried with the test client, not with a real editor
- `control`: messages that wait, settings, stopping, `!command`; `control/files`: undo, rewind (with a preview), branch; `control/state`: what an
  interface shows, the context view; `control/watch`: a turn of another process followed, the next question; events are numbered and the last 500
  come again; tests/control.rs
- `agentcli` (not upstream, D16): Claude Code, Codex and Antigravity as connections, for `-p`, `--json`, `-c` and
  `--resume`; `use`, `doctor`. Tried live on Windows on 2026-12-22 with Claude Code 2.1.354, Codex 0.179.0 and
  Antigravity 1.6.1. The tests use scripts in their place
- `agentcli` in the interactive session: each message is a run of the program in its own session (`ui/turn`), its tools,
  denials and use are shown (`ui/render`), Esc ends its process tree, what is typed meanwhile is the next turn, and
  commands about what the program does by itself say so; tests/cli_session.rs. On 2026-12-25 a turn and a follow-up
  worked with each of the three through ConPTY; tools, denials and Esc in this mode were only tried with scripts
- `agentcli/progress`: what a program is doing (a tool, background tasks after a result, thinking) and when it last
  printed a line of any kind, told to the displays ten times a second and never to the journal. `-p` shows it after 30
  seconds without output and then every 60 (`headless::Silence`), `--json` as `progress` events; every `--json` event has
  a `time`. The interactive session shows it under the activity line, the silence from 45 seconds on
- `budget` (not upstream): `--max-cost` and `--max-time` for one `-p` run, with defaults `max_cost` and `max_time` in
  config.json. Time stops a run through `Control`, as a cancel does (`Stop` says which it was). Cost: Claude Code's
  `--max-budget-usd` (2.1.358), and `Agent::max_run_cost` in the own loop, which counts the run and not the session as
  upstream's `max_cost_usd` does. Refused where no cost is known. Exit code 3, status `stopped_limit`

## Next (first unticked box in PLAN.md section 5)
- Phase 7: `server.rs`

## Open issues
- static.rust-lang.org is blocked for the runs, so rustup cannot add the windows-gnu and wasm32 targets. Windows code is
  checked in the run's cloud container instead (next section). Tests under Wine are close to Windows, not the same: the
  owner can run `cargo test` natively.
- D3: `ureq` with `rustls` uses the `ring` crypto provider (Rust, assembly and some C, compiled from source) rather than
  ureq's default `aws-lc-rs` (a large C library that needs CMake and NASM on Windows). A pure-Rust provider exists
  (`rustls-rustcrypto`, still a 0.1 pre-release): the owner may prefer it; it is one line in `runtime/src/net.rs`.
  rustls 0.23.49 marks `ring` deprecated because it has no post-quantum key exchange, so a later rustls may drop it.
- D8: `reedline` draws its own prompt and keeps its editor private, so it cannot run an input with a menu, a footer and a
  stage around it, nor treat a placeholder as one letter. `ui/buffer.rs` uses its `LineBuffer` (text, cursor, letters as
  people see them); keys, words, undo and vi are our own. Keys come from `crossterm`. The table is unchanged.
- The interactive terminal passes `cargo test --test terminal` in ConPTY on real Windows (2026-12-25); Wine's shows
  nothing even for `echo`. Not yet tried by hand in Windows Terminal: a paste of several lines, the wheel and a drag,
  Alt-V with a screenshot, Ctrl-G.
- Starting programs is what takes the tests' time on Windows. There `tests/common/programs.rs` lets their commands run
  without the profile (a script in bash's place, through RUSTHAND_BASH), git start no `git maintenance`, and everything
  a test program started end with it. The real login shell is tested in the runtime's `shell` and by
  `a_command_starts_in_a_login_shell`. On Linux and macOS nothing of this is done: every command of a test runs the login
  shell, and what a failed test left running is only ended where the test does it (tests/acp.rs).
- `proc::Tree::spawn` on Windows lets the suspended process go with `NtResumeProcess`, which Microsoft does not document
  but which every Windows since XP has, and Wine. Looking for its thread among all threads of the system took 0.16 to
  0.32 s for each program, one program at a time (2026-12-31); now it takes 0.02 s.
- `login`: when the first command has ended, four shells run in the background, one after the other: one without the
  profile, two login shells, one that is given the state. None can be saved: the two login shells show that the profile
  gives the same each time and in every session, the last that nothing is lost. A command that starts before they are
  done still runs the profile. Measured on 2026-12-26 on one busy Windows computer with 24 processors, Git for Windows
  and a profile of 145 functions, release build, five rounds: an empty command took 3.3 to 5.7 s with the login shell
  and 0.21 to 0.35 s later; later commands were fast 14.9 to 23.4 s (median 16.3) after the first one started. This
  depends on how long the login shell takes, about twice that after the first command, and so on the profile, the virus
  scanner and what else runs. It is once for each folder and environment in a process; sessions and hooks share it.
- `login`: every command runs the profile when that prints something, sets another value each time (a random number, the
  time, a new ssh-agent), uses the session, changes a limit or the folder, or reads a file by a relative path. What a
  profile takes from elsewhere (a file that only a program it runs knows of, the network) is read anew after 10 minutes.
  The Rust tests ran on Windows only; the shell commands were also tried with bash 5.2 on Linux, not with macOS' 3.2.
- On Windows the palette follows the setting and $COLORFGBG only: `crossterm` reads the console there and gives a
  terminal's answers as typed text, so the terminal is asked nothing (`Screen::answers`; `ui/theme.rs` follows a Unix
  terminal's background as it changes).
- Different from upstream on purpose: the welcome is text only (the drawn f is FreeHand's logo); a persistent
  MCP server is reached over 127.0.0.1 with a secret kept in the person's folder, not over a Unix socket, and so
  are an ACP client's servers, which run in the `acp` process itself, not in a worker each; the session does not take up a new context window that a refreshed model list gives it; the list of models is
  fetched when it is first asked for, not at the start.

- `agentcli`: Codex reports what its sandbox blocked only as a failed command, so RustHand cannot call that a denial.
  Codex refuses to work outside a Git repository (`--skip-git-repo-check` is not passed). Antigravity's `ERROR` step
  state and `denied_actions` are not in its documentation and may change.
- `agentcli`: a heartbeat is known only of Claude Code (2.1.358) while a tool runs. For its thinking and its background
  tasks, and for Codex and Antigravity, a long silence can be work or a hang; the line says that no heartbeat is known.
- `agentcli` in the interactive session: an image goes by its path, so one from the clipboard is refused; /rewind brings
  back files only, because the program keeps its own conversation; /context, /fork, /mcp, /skills and /login do not
  apply; nobody can approve a tool while it runs, so what the program's own settings do not allow is denied.
- `budget`: the interactive session, `control` and ACP do not apply the limits; only `-p` does. On 2026-12-31 both
  limits ended a run of the real Claude Code (2.1.358) on Windows, and the session went on after the time limit.
- `agentcli` over ACP: not supported yet; `Controller::open` refuses such a session and says where it works.

## Windows, for real
The owner's computer has Rust (stable, MSVC) and Git for Windows. With the owner's agreement the run of 2026-12-22 ran
the tests there, in this folder: `cargo +stable test --locked --workspace` (`+stable` keeps rustup from installing the
pinned toolchain; output goes to `target/`, which Git ignores). This found what Wine had passed: a file opened to append
cannot be locked on Windows, so no session, setting or sign-in worked there. Wine is a first look, not a proof: run the
tests natively, or have the owner do it, before calling anything done that touches files, processes or sockets.
The first `bash` on PATH there is the WSL launcher in System32, which `shell::find_bash` passes over.

## Windows check without rustup (cloud container, Ubuntu 24.04, Rust 1.97.0)
1. `apt-get update && apt-get download rust-1.97-src && apt-get install gcc-mingw-w64-x86-64 wine64 wine`; unpack the
   .deb with `dpkg-deb -x` and copy `usr/src/rustc-1.97.1/library` to `$(rustc --print sysroot)/lib/rustlib/src/rust/`.
2. Debian drops std's `windows-link` dependency; put it back: in `library/std/Cargo.toml` add
   `[target.'cfg(any(windows, target_os = "cygwin"))'.dependencies.windows-link]` with `path = "../windows_link"`; in
   `library/Cargo.lock` add a `windows-link` 0.0.0 package and name it in the dependencies of `std`.
3. Stage the sources, then with `RUSTC_BOOTSTRAP=1`:
   `cargo clippy -Zbuild-std=std,panic_abort,test --target x86_64-pc-windows-gnu --workspace --all-targets -- -D warnings`
   and the same with `cargo test`, with a runner that starts `wine` in a clean environment (`env -i HOME PATH
   LC_ALL=C.UTF-8 CARGO_PKG_NAME=rusthand RUSTHAND_UNDER_WINE=1 ...`: names that are not ASCII, a test's stand-in for a
   key, and Wine's pseudo-terminal, which shows nothing).
4. For Phase 8: the same Ubuntu release has `libstd-rust-1.97-dev-wasm32`.

## Conventions
- Pushing is done from the owner's Windows side, where `gh` is signed in (`gh auth switch` is never needed: the active
  account administers KoalaFacts). The Linux VM has no credentials.
- The VM's disk is small (10 GB, `$HOME/target` fills it): a linker that dies with a bus error means it is full. Remove
  `$HOME/target/debug/incremental` and build with `CARGO_INCREMENTAL=0`.
- Hold lock files with `util::FileLock` only. A plain `File` lock outlives its drop while another thread is starting a
  program (the child has a copy of the handle until it has started).
- A command in a test must do no harm even when the feature under test fails to stop it.
- Different from upstream on purpose: `rusthand trust` (upstream asks in its interface only); hooks run in the same bash
  as the model's commands; projects are read from `.rusthand/` as well as `.freehand/`.
- Shell (owner, 2026-12-22): bash on every platform, no PowerShell fallback; most people have Git for Windows (D13).
- The owner's reason for this version (2026-12-22): full cross-platform support. Windows, Linux and macOS are equals; a
  box is not done until its Windows build and tests have been checked (section above).
- Names: `brand.rs` holds everything that says "freehand" upstream. Data is in `$RUSTHAND_HOME` (`~/.rusthand`).
  Commands get the session directory as both `RUSTHAND_SESSION` and `FREEHAND_SESSION`.
- Every network wait goes through `net::Socket`. On Windows, shutting a socket down does not wake a thread that is blocked
  reading it (Linux and macOS do wake), so a blocking read there could not be cancelled. Never block in a plain
  `TcpStream` read that a person may want to interrupt.
- JSON that is sent, stored or hashed goes through `pyjson`, never `serde_json::to_string`.

## Run log
- 2026-12-22: restarted from Phase 0 on a new computer; the previous computer's copy is retired. Plan and skeleton
  rebuilt from the original planning conversation.
- 2026-12-22: Copy `prompt.md`: done.
- 2026-12-22: `util.rs`, `pricing.rs`, `tools.rs`: done.
- 2026-12-22: Add `rust-toolchain.toml`: done.
- 2026-12-22: `errors.rs`, `images.rs`, `shellenv.rs`: done.
- 2026-12-22: `sse.rs` and `calltrace.rs`: done.
- 2026-12-22: `wsclient.rs`, tested: done.
- 2026-12-22: Test harness: fake provider: done.
- 2026-12-22: `auth.rs`: key storage: done.
- 2026-12-22: `providers/responses.rs`: done.
- 2026-12-22: `providers/chat.rs`: done.
- 2026-12-22: `providers/anthropic.rs`: done.
- 2026-12-22: `providers/convert.rs`: done.
- 2026-12-22: `Agent` state: done.
- 2026-12-22: `tool_bash`: locating: done.
- 2026-12-22: `call_model`: done.
- 2026-12-22: `compaction.rs` and: done.
- 2026-12-22: `session.rs`: done.
- 2026-12-22: `main.rs`: `-p`: done.
- 2026-12-22: `check`: done.
- 2026-12-22: `sessions`, `trace`: done.
- 2026-12-22: `snapshots.rs`: done.
- 2026-12-22: `gitflow.rs`: done.
- 2026-12-22: `modelicons.rs`: done.
- 2026-12-22: `inputs.rs`: done.
- 2026-12-22: pushed to KoalaFacts/RustHand; from here on every box goes through a pull request.
- 2026-12-22: Line editor: done.
- 2026-12-22: Renderer: done.
- 2026-12-22: REPL loop: done (all commands but /mcp, which needs Phase 6).
- 2026-12-22: Full-screen mode: done; ConPTY not tried on real Windows.
- 2026-12-22: mcp.rs: done (Linux and, under Wine, Windows; only fake servers).
- 2026-12-22: acp.rs: done, with the first half of control.rs (box split in PLAN.md). 
- 2026-12-22: acp_mcp.rs: done (418 tests on Linux; mcp, acp and acp_mcp under Wine too).
- 2026-12-22: control.rs, second part: done (427 tests on Linux; lib, acp, control and repl under Wine too).
- 2026-12-24: control.rs, third part: done.
- 2026-12-25: merged main into phase-5-line-editor's work; agent programs in the interactive session; control characters shown, not sent to the terminal; network and device paths never looked at; a fork keeps the names of a client's MCP servers.
- 2026-12-26: phase-5-line-editor merged into interactive-cli; the terminal runs agent programs, ACP still refuses them.

# RustHand

A pure Rust port of [microsoft/FreeHand](https://github.com/microsoft/FreeHand), an agent harness that gives the model
one `bash` tool and control over its own context. It is an independent project, not made or endorsed by Microsoft.

There is no Python and no hand-written JavaScript in it, and Windows, Linux and macOS are treated alike.

**It is unfinished.** The interactive terminal, one-shot tasks and session management work and are tested against scripted
services; it has not been tried against a real model yet. The web and the desktop interfaces are still to come.
[PLAN.md](PLAN.md) has the plan, [PORTING_STATUS.md](PORTING_STATUS.md) where it stands.

## Try it

You need [Rust](https://rustup.rs) and, on Windows, [Git for Windows](https://git-scm.com/download/win) for its bash.

```
cargo install --git https://github.com/KoalaFacts/RustHand rusthand
rusthand login            # ChatGPT plan; or `rusthand login openai`, `rusthand login anthropic`, ...
rusthand doctor           # what is set up, without calling anyone
rusthand                  # an interactive session here; /help lists its commands and keys
rusthand -p "What does this project do?"
rusthand -c -p "And how is it tested?"
```

Instead of an API you can use an agent program you have installed and signed in to. It does the work with its own
sign-in, tools and permissions; RustHand sends the task, shows what happens and keeps the session:

```
rusthand --provider claude-code -p "What does this project do?"   # or codex, or antigravity
rusthand -c -p "And how is it tested?"                            # goes on in the same session
rusthand --provider claude-code                                   # an interactive session with it
rusthand use claude-code                                          # for every new session; `rusthand use` lists them
```

When `-p` has printed nothing for 30 seconds, and then once a minute, a line on stderr says how long the turn has taken,
what the program is doing and when it was last heard from. A command that runs for long looks like the first line; if
Claude Code is stuck, the last time grows, because it reports every 30 seconds while a tool runs:

```
  … 12m 30s: running $ cargo test (12m 03s) · last heard from Claude Code 4s ago · 14:32:05
  … 26m 30s: running $ cargo test (26m 03s) · last heard from Claude Code 14m 04s ago · 14:46:05
  … 40m 10s: waiting for background tasks: Run the suites (12m 40s) · last heard from Claude Code 12m 38s ago (no heartbeat known for this) · 14:59:45
```

With `--json` the same comes as an event of the type `progress`, and every event has the `time` it was printed (UTC).

RustHand never skips a program's approvals. With `-p` nobody can be asked, so what needs approval is denied, and
RustHand says so. What is allowed is set in the program's own settings.

Commands run with your own permissions. There is no sandbox.

## Licence

MIT, as upstream. See [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](crates/cli/assets/THIRD_PARTY_NOTICES.md).

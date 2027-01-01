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

A run that nobody watches can be given limits:

```
rusthand --max-cost 5 --max-time 2h -p "Fix the failing tests"
rusthand --max-cost off -p "..."                                  # without the default, for this run
```

The defaults are `"max_cost": 5` (US dollars) and `"max_time": "2h"` (`90s`, `30m`, `1h30m`) in `config.json` in
RustHand's data folder (`~/.rusthand`). There is no limit unless you set one. They hold for one `-p` call each, also with
`-c` and `--resume`; an interactive session has no such limits, nor has an editor's (`rusthand acp`).

- **Time**: when it is up, the program and all it started are stopped, as with Ctrl+C.
- **Cost** is not a hard cap: it is checked after each model call, so the last one can pass it. It counts at API prices.
  Claude Code checks it with its own `--max-budget-usd`; for models RustHand calls itself, it checks before the next
  call. Codex and Antigravity do not report a cost, and some models have no known price: there `--max-cost` is refused,
  and a default is left out with a line that says so.

The session is kept, and a message on stderr says which limit it was, what is known of the cost, and how to go on:

```
Stopped after 2h 00m: the time limit of 2h 00m (max time) is reached. Cost: not known.
The session is kept. To go on with it: rusthand --resume 20261231-190512-a1b2c3 -p "..."
```

With `--json` the `result` event then has the status `stopped_limit` and a `limit`, such as
`{"name": "max_time", "value": 7200.0}` (seconds, or dollars for `max_cost`).

Exit codes of `-p`: 0 it ended, 1 it failed, 2 nothing was started, 3 a limit ended it, 130 interrupted.

RustHand never skips a program's approvals. With `-p` nobody can be asked, so what needs approval is denied, and
RustHand says so. What is allowed is set in the program's own settings.

Commands run with your own permissions. There is no sandbox.

## Licence

MIT, as upstream. See [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](crates/cli/assets/THIRD_PARTY_NOTICES.md).

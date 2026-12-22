# RustHand

A pure Rust port of [microsoft/FreeHand](https://github.com/microsoft/FreeHand), an agent harness that gives the model
one `bash` tool and control over its own context. It is an independent project, not made or endorsed by Microsoft.

There is no Python and no hand-written JavaScript in it, and Windows, Linux and macOS are treated alike.

**It is unfinished.** The interactive terminal, one-shot tasks and session management work and are tested against scripted
services; it has not been tried against a real model yet. MCP, the web and the desktop interfaces are still to come.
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

Commands run with your own permissions. There is no sandbox.

## Licence

MIT, as upstream. See [LICENSE](LICENSE) and [THIRD_PARTY_NOTICES.md](crates/cli/assets/THIRD_PARTY_NOTICES.md).

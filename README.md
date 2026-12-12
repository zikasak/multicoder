<img src="assets/icon.svg" width="64" height="64" alt="">

# MultiCoder

Created in [T3 Code](https://t3.codes).

## Running

A minimal desktop app built with [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui), Zed's GPU-accelerated UI framework.

```sh
cargo run
```

`gpui_platform` is built with `runtime_shaders` so macOS builds don't need the Xcode Metal Toolchain, and with `font-kit` for native text rendering.

## Conversations

Each conversation runs a coding agent — [Claude Code](https://docs.anthropic.com/en/docs/claude-code) or [pi](https://github.com/earendil-works/pi), chosen before the first prompt — in its project folder or worktree, driven through the [`claude-codes`](https://github.com/meawoppl/rust-code-agent-sdks) and [`pi-codes`](https://github.com/meawoppl/rust-code-agent-sdks) crates. Assistant replies stream into the conversation token by token; prompts sent while a turn is running queue up and are answered in order.

Requires the `claude` CLI (installed and signed in) or the `pi` CLI (Node 22+, with a configured provider) to be installed.

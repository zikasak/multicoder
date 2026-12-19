<img src="assets/icon.svg" width="64" height="64" alt="">

# MultiCoder

[![CI](https://github.com/zikasak/multicoder/actions/workflows/ci.yml/badge.svg)](https://github.com/zikasak/multicoder/actions/workflows/ci.yml)

A native desktop app for running coding agents on your projects. MultiCoder shows your projects and their conversations in a sidebar; each conversation drives a coding agent — [Claude Code](https://docs.anthropic.com/en/docs/claude-code), [pi](https://github.com/earendil-works/pi) or [Antigravity](https://antigravity.google) — in the project folder or in a git worktree of it. Replies stream into the conversation token by token, with thinking blocks and tool calls kept in the order the agent produced them.

Built on [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui), Zed's GPU-accelerated UI framework, in Rust.

## Features

- **Projects and conversations** — add project folders, open conversations per project, and chat with an agent in each one.
- **Three agent backends** — pick Claude Code, pi or Antigravity before the first prompt, and choose the agent's model and thinking level from a picker (the pi and Antigravity catalogs are fetched from the CLI, never hardcoded).
- **Streaming turns** — thinking, reply text and tool calls render as ordered blocks as the agent produces them; markdown replies have clickable links, and conversation text is selectable and copyable.
- **Session resume** — each conversation keeps a CLI session id; after an app restart (or a crashed process) the agent resumes that id, so the conversation's history carries over.
- **Permission modes** — every conversation has one of three modes: *Supervised* (ask before every non-read tool call), *Allow edits* (also lets file edits through), *Full access* (ask for nothing). Approvals surface as prompts in the conversation.
- **Worktrees** — a conversation can run in the project folder or in its own `git worktree`, checked out on its own generated branch when the first prompt arrives. A *worktree source* picker chooses what the branch is cut from — origin's default branch, the project folder's current checkout, or a named branch — and the cut is taken from current code after a fetch.
- **Settings** — a settings window (⌘-,) holds the defaults new conversations start with: permission mode, agent model and thinking level, project-folder-vs-worktree, and the prefix new worktree branches are named under.
- **Persistence** — projects, conversations, messages and choices are stored in SQLite at `~/.multicoder/multicoder.db` and reloaded on startup. The app still runs if the store can't be opened, just without persistence.
- **Self-update** — the sidebar footer carries *check for updates* / *update*, which download the platform's release asset from GitHub, verify it against the release's `SHA256SUMS.txt`, swap the installation in place and restart. (Hidden in `cargo run` builds, which have no installation to replace.)
- **Safe deletion** — right-click a project or conversation to delete it, after a confirmation prompt. Deleting a conversation also removes its worktree; deleting a project leaves the project folder on disk.

## Requirements

- **Running:** macOS 11+ (Apple Silicon) or Linux (x86_64), plus one of:
  - the [`claude` CLI](https://docs.anthropic.com/en/docs/claude-code), installed and signed in,
  - the [`pi` CLI](https://github.com/earendil-works/pi) with a working provider (Node 22+), or
  - the Antigravity CLI (`agy`), installed and signed in.
- **Building from source:** a stable Rust toolchain (edition 2024). On Linux, the system libraries GPUI and the app need: `libfontconfig-dev`, `libfreetype-dev`, `libsqlite3-dev`, `libwayland-dev`, and the X11/XCB development packages (`libx11-xcb-dev`, `libxkbcommon-dev`, `libxkbcommon-x11-dev`, `libxcb-randr0-dev`, `libxcb-xfixes0-dev`).
- **Worktrees:** `git` on PATH.

## Install

Download the archive for your platform from the [releases page](https://github.com/zikasak/multicoder/releases):

| Platform | Asset |
| --- | --- |
| macOS (Apple Silicon) | `MultiCoder-<version>-macos-arm64.zip` |
| Linux (x86_64) | `multicoder-<version>-linux-x86_64.tar.gz` |

The macOS app is ad-hoc signed, not notarized, so Gatekeeper won't trust it on first download — clear the quarantine attribute once:

```sh
xattr -dr com.apple.quarantine /path/to/MultiCoder.app
```

After that, the app's own updater keeps it current.

## Build and run

```sh
cargo run
```

`gpui_platform` is built with `runtime_shaders` (no Xcode Metal toolchain needed on macOS) and `font-kit` (native text rendering), and dependencies are compiled at `opt-level = 2` even in dev builds because unoptimized GPUI renders too slowly. When launched from the GUI, the app imports your login shell's `PATH`, so `claude`, `pi` and `agy` are found wherever your shell finds them.

## Tests

```sh
cargo test                                  # unit tests (live tests are #[ignore]d)
cargo test --features test-support          # also the GPUI-harness editing tests (macOS only)
cargo test -- --ignored                     # live smoke tests against the real claude / pi / agy CLIs
```

The live tests need `claude` on PATH and signed in, `pi` on PATH with a working provider (the pi test expects the `omlx` provider's server to be running), or `agy` on PATH and signed in. `test-support` is off by default because it pulls in criterion, proptest and plotters.

## How it works

A single window whose root view is the workspace (`src/workspace.rs`); `src/main.rs` only registers key bindings (⌘-q quits, ⌘-, opens settings) and opens it.

- **Agent backends (`src/claude.rs`, `src/pi.rs`, `src/antigravity.rs`)** spawn each conversation's CLI on a tokio task and talk to it over two `mpsc` channels: prompts go in, events (`TurnStart`, `Delta`, `Thinking`, `TurnDone`, `Failed`, `Approval`) come out. Prompts sent during a running turn queue up and are answered in order. The CLI process starts lazily on the first prompt and is reused across turns; dropping the conversation ends the task and the process. Claude's tool approvals are decided by the app itself through a `PreToolUse` hook; pi's are gated by a generated extension (`src/pi_permissions.ts`) that calls back into the app; Antigravity speaks the Agent Client Protocol over stdio (`agy acp`), so its approvals arrive as `session/request_permission` requests the app answers with the user's verdict.
- **Worktrees (`src/git.rs`, `src/worktree.rs`)** wrap the `git` CLI. The check-out runs on a dedicated thread before the session starts; prompts arriving meanwhile queue up, and a failed check-out becomes an in-conversation note that the next prompt retries. Removal only touches folders strictly inside `~/.multicoder/worktrees`.
- **Text input (`src/text_area.rs`)** is a custom GPUI text editor built from scratch — an `EntityInputHandler`, a custom element for shaping and painting, grapheme-aware cursoring, and UTF-8/UTF-16 translation for the platform IME. It also hosts the model-picker modal.
- **Persistence (`src/store.rs`)** keeps everything in SQLite (`rusqlite`) at `~/.multicoder/multicoder.db`, writing each change as it happens; a store that cannot be opened degrades to a disabled one.
- **Updates (`src/updater.rs`)** run all blocking I/O on dedicated threads and stream events back over a channel, the same shape the agent backends use.

Data lives under `~/.multicoder/`: the database, the `worktrees/` folder conversations check out into, and the pi permission extension.

## Releases

Versioning is automated by [release-please](https://github.com/googleapis/release-please): pushes to `main` keep a `chore(main): release X.Y.Z` PR open that bumps the version and writes `CHANGELOG.md`; merging it tags the release, and CI builds the platform archives, generates `SHA256SUMS.txt`, and attaches them to the GitHub Release — the assets the updater installs from.
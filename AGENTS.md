# AGENTS.md

This file provides guidance to coding agents working with code in this repository.

## What this is

MultiCoder is a native macOS desktop app (Rust, edition 2024) built on [GPUI](https://github.com/zed-industries/zed/tree/main/crates/gpui), Zed's GPU UI framework. It shows projects and their conversations; each conversation drives a coding agent, either Claude Code (via the `claude-codes` crate) or pi (via the `pi-codes` crate), in the project folder or a worktree of it.

## Commands

```sh
cargo run                                   # build and launch the app
cargo build
cargo clippy
cargo fmt
cargo test                                  # unit tests (live tests are #[ignore]d)
cargo test --features test-support          # also runs the GPUI-harness editing tests in text_area.rs (macOS only)
cargo test -- --ignored                     # live smoke tests against the real `claude` / `pi` CLIs
cargo test --features test-support <name>   # run a single test by name filter
```

- The live tests (`session_answers_a_prompt` in `src/claude.rs` and `src/pi.rs`) need `claude` on PATH and signed in, or `pi` on PATH (Node 22+) with a working provider. The pi test expects the `omlx` provider's server to be running. `live_check_latest` in `src/updater.rs` hits the GitHub releases API and needs network access.
- `test-support` is off by default because `gpui/test-support` pulls in criterion, proptest and plotters.
- `gpui_platform` uses `runtime_shaders` (so the Xcode Metal toolchain isn't needed) and `font-kit`. Dependencies are built at `opt-level = 2` even in dev builds, because unoptimized GPUI renders too slowly.

## MCP servers

`.pi/mcp.json` is the project's MCP config. pi reads it when it runs in this repo. It defines one server:

- **`gpui`**: `https://gitmcp.io/zed-industries/gpui`, a remote HTTP server with no auth that exposes the `zed-industries/gpui` repository. GPUI has little documentation, so use it before guessing at APIs (elements, `Context`/`Window`, actions and key contexts, `EntityInputHandler`, test harness). Its tools:
  - `fetch_gpui_documentation`: fetches the repo's main documentation. Call it first for general questions.
  - `search_gpui_documentation`: semantic search over that documentation.
  - `search_gpui_code`: code search in the repo, paginated at 30 results per page. Best for finding real usage of an API.
  - `fetch_generic_url_content`: fetches an absolute URL referenced by the docs.

The app depends on the crates.io release `gpui = "0.3.0"`, so treat the repo's `main` branch as a guide and check signatures against the version in `Cargo.lock`, for example in `~/.cargo/registry/src/*/gpui-0.3.0`.

## Architecture

There is a single window, and its root view is `Workspace` (`src/workspace.rs`). `main.rs` only registers key bindings and opens that window.

**Agent backends (`src/claude.rs`, `src/pi.rs`)** follow the same pattern:
- `ClaudeSession::start` / `PiSession::start` spawns a task on a lazily created **multi-thread tokio runtime with 1 worker**. It must not be current-thread, because nothing ever calls `block_on` in production. The task owns the CLI client. The UI must never run CLI or tokio work on the GPUI main thread.
- The UI talks to the task over two unbounded `mpsc` channels: prompts go in through `session.send()`, and events (`TurnStart`, `Delta(text)`, `Thinking(text)`, `TurnDone`, `Failed(msg)`) come out. Prompts sent during a running turn queue up and are answered in order.
- The CLI process starts lazily on the first prompt and is reused across turns, so history carries over. Each conversation runs its CLI under a session id the app stores (`conversations.agent_session_id`), and both CLIs persist their sessions on disk under that id: a start after an app restart — or after the process died — resumes the id (`claude --resume`, pi's idempotent `--session-id`), so the agent keeps the conversation's history instead of beginning over. A start that fails to resume surfaces the error and the next prompt begins a fresh session. Dropping the session's sender (when the conversation is dropped) ends the task and the process.
- Each backend numbers its sessions with its own `AtomicUsize`, so session IDs are only unique within one backend. Events are therefore matched to a conversation by backend kind **and** id.
- Each conversation has a permission mode (`src/permissions.rs`): *Supervised* asks before every non-read tool call, *Allow edits* also lets file edits through, and *Full access* asks for nothing. For Claude the app decides every call itself (`claude::verdict`), so the user's allow and ask rules can't override the mode: a `PreToolUse` hook registered in the control-protocol handshake answers allow or ask (a hook's ask overrides allow rules), and `can_use_tool` requests (`--permission-prompt-tool stdio`) are shown to the user only when the verdict is ask. Deny rules still apply. pi has no approvals of its own, so every session loads `src/pi_permissions.ts` (written to `~/.multicoder/pi/`, mode passed in `MULTICODER_PERMISSIONS`), which gates calls with `ctx.ui.confirm`; answering those needs raw stdin writes, so pi sessions run on the small `PiProcess` client instead of `PiRpcClient`. Approvals surface as an `Approval` event and are answered over a separate channel, because the turn waiting on one blocks the command queue. A mode change respawns the CLI after the current turn.
- `pi::list_models()` runs a short-lived `pi --mode rpc` session to fetch the model catalog for the picker. pi models are never hardcoded.

**Workspace (`src/workspace.rs`)** puts the two backends behind enums: `Backend` (session handle), `AgentStream` (receiver), `AgentEvent` and `AgentModel`. `watch_agent` spawns a GPUI task (`cx.spawn_in`) that awaits the stream and passes each event to `apply_agent_event`, which folds it into the conversation's ordered blocks — thinking, reply text and tool calls are kept in the order the agent produced them, and the streaming turn renders as that sequence. A `Conversation` holds its own `TextArea` prompt entity, so each one keeps its own draft, cursor and selection. Its agent and model are chosen before the first prompt.

**Persistence (`src/store.rs`)** keeps projects, conversations and messages in SQLite (`rusqlite`) at `~/.multicoder/multicoder.db`, next to the `~/.multicoder/worktrees` folder conversations check out into. A turn's thinking, reply text and tool calls are stored one block per row — the messages table's `kind` column — and rendered in the order the agent produced them, so a second thinking stage shows up after the reply it followed. The `Workspace` loads everything on startup and writes each change as it happens — new projects and conversations, titles, messages, model and thinking picks, worktree choices, CLI session ids, sidebar expansion. Writes run synchronously on the GPUI main thread (single-row inserts, well under a frame budget); a store that cannot be opened degrades to a disabled one, so the app still runs without persistence.

**Settings (`src/settings.rs`)** is a second window — the sidebar's settings row or cmd-, opens it — holding the defaults new conversations start with: the permission mode, the agent model and its thinking level, whether the conversation runs in the project folder or a new worktree, and the prefix new worktree branches are named under (default `multiCoder`). The window edits the workspace's `Defaults` through an entity handle and re-renders through an observer, and every change applies at once: the workspace writes it to the store's single `defaults` row, and a conversation copies the defaults when it is created and keeps its own choices from then on. pi's model catalog is the workspace's, loaded once and shared with the conversation picker.

**Worktrees (`src/git.rs`)** are real, but lazy: picking *New worktree* for a conversation that hasn't started is only a pending choice — the conversation's **first prompt** runs `git worktree add` (on a dedicated thread, never the main one) to check the project out under `~/.multicoder/worktrees/<project>/<branch>` on its own generated branch — `<prefix>/<16 random letters and digits>`, the prefix from the settings (default `multiCoder`) — and only then does the agent session start, there. A *Worktree source* picker chooses what the branch is cut from — origin's default branch (the default), the project folder's current checkout, or a named branch — and the choice is persisted with the worktree. Before the check-out runs, origin is fetched and a named source branch is fast-forwarded to its remote copy (`fetch_origin`, `sync_branch`), so the worktree starts on current code rather than a stale local copy; when the branch is checked out somewhere the fast-forward cannot reach, the cut comes from the remote-tracking ref instead. Prompts that arrive while the check-out runs queue up and are sent in order once the session starts; a failed check-out becomes an in-conversation note and **no session starts** — the prompts keep waiting, and the next prompt retries the check-out. Switching back to the project folder before the first prompt just clears the pending choice. `src/git.rs` wraps the `git` CLI (`default_branch`, `branches`, `fetch_origin`, `sync_branch`, `add_worktree`, `remove_worktree`); every call blocks, so the workspace runs them on threads and folds the result back over a channel.

**Deleting (`src/worktree.rs`)**: right-clicking a project or conversation in the sidebar opens a context menu whose *Delete* asks for confirmation through a native prompt. Deleting a conversation forgets it and removes its worktree; deleting a project forgets it and all its conversations (removing their worktrees) but leaves the project folder on disk. Removal runs on a background thread and treats the stored path as untrusted: only folders strictly inside `~/.multicoder/worktrees` are removed, never one that is or contains an open project folder or holds its own `.git` directory. Every removal runs `git worktree remove --force` (the branch is kept); a registered worktree git fails to remove is left alone, and only a folder git never registered is deleted directly. The confirmation states that deletion is not reversible. Dropping a conversation now ends its agent at once, even mid-turn, so it stops touching the folder before removal starts.

**Text input (`src/text_area.rs`)** is a custom GPUI text editor built from scratch: an `EntityInputHandler` implementation, a custom `Element` for shaping, soft wrapping and painting, and grapheme-aware cursoring with `unicode-segmentation`. It converts between UTF-8 and UTF-16 offsets for the platform IME. The file also contains the model-picker modal (`model_modal`, which has provider rail, model and thinking columns and is rendered in a `Context<Workspace>`) and that modal's `SearchField` input. Key bindings depend on three key contexts, all set in `bind_keys`: `TextArea`, `ModelModal` and `SearchField`. Enter, Up, Down and Escape are deliberately left unbound in `SearchField` so that `ModelModal` handles them.

**`src/scrollbar.rs`** is a custom scrollbar `Element` with smooth scrolling, used by both the conversation view and the text areas.

**Updates (`src/updater.rs`)** self-update the app from this repository's GitHub releases. The sidebar footer carries the *check for updates* and *update* controls — hidden when the build runs outside an installed bundle (a `cargo run` build), because there is no installation to replace. A check fetches the latest release from the GitHub API and compares its tag with the compiled-in `CARGO_PKG_VERSION`; an update downloads the platform's release asset, verifies it against the release's `SHA256SUMS.txt`, extracts it (`ditto` for the macOS `.app` bundle, `tar` for the Linux binary), swaps the installation in place — keeping a `.old` backup that the next launch removes — and restarts onto the new version (`open -n` through a detached shell on macOS, `exec` on Linux). All blocking I/O runs on a dedicated `std::thread` and streams events back over an unbounded channel, the same shape the agent backends use; the UI task awaits the channel inside `cx.spawn_in`.

## Releases

Versioning is automated by [release-please](https://github.com/googleapis/release-please) (`.github/workflows/release-please.yml`): on every push to `main` it reads the Conventional Commits and keeps a `chore(main): release X.Y.Z` PR open that bumps the `version` in `Cargo.toml` and writes `CHANGELOG.md` (config in `release-please-config.json`, released versions tracked in `.release-please-manifest.json`). Merging that PR tags `vX.Y.Z` and creates the GitHub Release; the workflow then runs `ci.yml` against the tag via `workflow_dispatch` — GitHub does not trigger workflows for `GITHUB_TOKEN`-authored events, so the tag push alone would not — and `ci.yml`'s release job attaches the platform archives and `SHA256SUMS.txt` to that release, the assets the updater (`src/updater.rs`) installs from.

The manifest starts at `0.0.0`, which release-please treats as "nothing released yet", so the first release is the rust strategy's initial version, `0.1.0`, matching `Cargo.toml`. Release PRs are opened with `GITHUB_TOKEN`, so they deliberately get no `pull_request` CI run; the merge to `main` runs CI.

## Conventions

- Keep comments short and sparse. Comment only what the code can't say: the *why* behind a non-obvious choice (threading constraints, design trade-offs, platform quirks), in a sentence or two. Don't restate what the code does, narrate history, or enumerate edge cases the code already handles.
- Commit messages and pull request titles follow Conventional Commits: `type(optional scope): description`. Use `feat`, `fix`, `docs`, `refactor`, `test`, `perf`, `chore`, `build` or `ci`; write the description in lowercase imperative mood with no trailing period (`feat(store): resume CLI sessions by id`, not `Added session resume`). A breaking change marks the type with `!` and adds a `BREAKING CHANGE:` footer. Pull requests here squash into one commit whose subject is the PR title, so the title has to read as a complete change on its own; the body carries the details. Scope is the area touched when one is obvious (`store`, `pi`, `claude`, `text-area`, `workspace`, `ci`), omitted otherwise.

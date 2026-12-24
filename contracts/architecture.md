# Architecture

## Components

### Application entry

- Starts the GPUI application and registers the Quit and OpenSettings actions and their key bindings
- Opens the single workspace window, centres it and focuses its prompt
- Imports the login shell's PATH into the process environment before any thread is spawned
- Deletes the `.old` backup a previous update left beside the installation
- Intercepts cmd-c keystrokes to copy the conversation's text selection
- Quits the app when its last window closes

### Workspace UI

- Lists open projects and their conversations in the sidebar and holds the current selection
- Creates conversations that copy the workspace defaults and keeps each one's blocks, approvals, questions, agent and model
- Folds agent events into ordered conversation blocks and autoscrolls a streaming turn only while the view sits at the bottom
- Sends prompts to the conversation's agent session and answers approvals, questions and skipped questions
- Starts the worktree check-out for a conversation's first prompt on a background thread and queues prompts until it settles
- Deletes conversations and projects and hands their worktrees to the removal path
- Renders the approval cards, question card, worktree and source pickers, context menu and update footer

### Prompt text area

- Edits the conversation prompt: typing including IME composition, newlines, soft wrapping and cursor-following scrolling
- Moves the cursor grapheme-aware and converts UTF-8 and UTF-16 offsets for the platform IME
- Handles mouse and shift selection plus clipboard cut, copy and paste
- Hosts the model picker modal with provider rail, model list and thinking levels, and the SearchField its search uses
- Detects the `@` mention query at the caret and reports the picker's key events back to the text area
- Exposes the prompt text to the workspace on submit

### Mention picker

- Lists the conversation folder's files as root-relative paths for the `@` picker
- Skips dotfiles, dependency and build folders, symlinked folders and broken links, bounded by file, depth and row limits
- Ranks paths against the query as case-insensitive whitespace-separated subsequence matches
- Renders the picker rows the user picks from

### Markdown renderer

- Parses agent markdown into a block document with pulldown-cmark and renders every block as a styled GPUI element
- Tolerates half-written markdown so a streaming reply renders sensibly
- Renders inline runs as styled text ranges and keeps text selectable
- Hit-tests clicks on link ranges and opens them in the browser

### Selectable text

- Supplies the read-only selectable text element conversation messages are rendered with
- Folds mouse drags into a shared text selection store and refreshes the window
- Claims a document-order ordinal per block and registers its text so a selection spanning blocks can be resolved at copy time

### Scrollbar

- Draws a vertical scrollbar overlay over a scroll container and hides it when the content fits
- Drags the thumb, jumps on a track click and forwards wheel scrolling
- Smooths mouse-wheel scrolling of its container while leaving trackpad scrolling to the container

### Permission and question model

- Defines the three permission modes and their store spellings, with unknown values falling back to the most restrictive mode
- Summarises a tool call's input for the approval card, bounded to a fixed detail length
- Defines the question and question option types the backends map their own ask mechanisms onto

### Store

- Keeps projects, conversations and their message blocks in SQLite at `~/.multicoder/multicoder.db`
- Migrates the schema up to the version this build writes and reads unknown or missing values as the built-in defaults
- Loads the whole workspace on startup and writes every change synchronously as it happens
- Stores each block of a turn as its own row so the order the agent produced it in survives a restart
- Holds the single defaults row the settings window edits
- Degrades to a disabled store when the database cannot be opened, so loads come back empty and writes do nothing

### Settings window

- Opens as a second window from the sidebar's settings row or cmd-, and brings the open one to the front instead of opening another
- Edits the workspace's Defaults through an entity handle so every change applies at once and re-renders through its observer
- Offers the permission mode, the agent model with its thinking level, the worktree choice and the worktree branch prefix
- Shows pi's and Antigravity's model catalogs from the workspace, with a notice and a retry when a catalog fails to load

### Git worktree management

- Wraps the `git` CLI for default_branch, branches, fetch_origin, sync_branch, add_worktree and remove_worktree
- Brings the local copy of a source branch up to date and cuts from the remote-tracking ref when the fast-forward cannot reach it
- Removes a worktree with `git worktree remove --force` on a background thread, keeping the branch
- Refuses to remove anything that is not strictly inside `~/.multicoder/worktrees`, or that is or holds an open project folder or a `.git` directory

### Updater

- Checks the GitHub releases API for the newest release and compares its tag with the compiled-in version
- Downloads the platform's release asset, verifies it against the release's SHA256SUMS.txt and reports download progress
- Swaps the new bundle or binary in for the running installation, keeping a `.old` backup, and restarts onto it
- Hides its controls when the build runs outside an installed bundle and reports a failed check or install for retry
- Runs every blocking step on a dedicated thread and streams UpdateEvents back over an unbounded channel

### Agent backends

- Drive the coding agents - Claude Code, pi and Antigravity - one long-lived session per conversation, each on its own tokio runtime thread, streaming turn, tool, approval, question and failure events to the UI over an unbounded channel
- Start each CLI lazily on the conversation's first prompt and reuse the process across turns, so history carries over; dropping the conversation ends the session and its process
- Resume the conversation's stored CLI session id after a restart, and fall back to a fresh session when a resume fails
- Report the session id back where the agent assigns its own, so the conversation can store it
- Enforce the conversation's permission mode: Claude's verdict decides every call through a PreToolUse hook, pi loads the app's permission-gate extension, and Antigravity's execution mode plus the skip-permissions flag settle the rest
- Write and load the pi permission-gate and ask_user extension under the user's home directory with the conversation's mode in MULTICODER_PERMISSIONS, treating that TypeScript file as data the backend produces and consumes
- Surface mid-turn questions - Claude's AskUserQuestion tool and pi's ask_user tool - as question events and answer them with the user's picks
- Answer approvals on the channel separate from prompts, because the turn waiting on one blocks the command queue
- List pi's and Antigravity's model catalogs from short-lived probe sessions run in an empty probe directory; Claude's models come from the claude-codes catalog
- Number session ids per backend, so events are matched to a conversation by backend kind and id

## Data flow

- **Workspace UI → Store**: The workspace loads all projects, conversations, messages and the defaults row on startup and writes every change synchronously on the GPUI main thread as it happens.
- **Settings window → Workspace UI**: The settings window edits the workspace's Defaults entity in place through an entity handle and reads the pi and Antigravity model catalogs the workspace holds.
- **Workspace UI → Git worktree management**: The workspace hands worktree check-outs and removals to background threads that run the `git` CLI and fold the result back over a channel.
- **Prompt text area → Workspace UI**: A submitted prompt hands its text to the workspace, which sends it to the conversation's agent; the workspace also drives the prompt's selector chip and mention state.
- **Prompt text area → Mention picker**: The prompt area reports the `@` query at the caret; the picker lists the conversation folder's files and returns the path the user picked, which lands in the prompt as plain text.
- **Workspace UI → Markdown renderer**: The workspace passes each conversation block's text to the markdown renderer and threads a text-render context through it so the rendered blocks stay selectable.
- **Markdown renderer → Selectable text**: The renderer renders every text block as a selectable element registered in the workspace's text selection store.
- **Workspace UI → Scrollbar**: The workspace gives the conversation view and the prompt a scroll handle and a scrollbar state the overlay element renders against.
- **Workspace UI → Updater**: The workspace calls the updater's check and install from a dedicated thread and awaits the UpdateEvents they stream back to drive the sidebar footer.
- **Workspace UI → Agent backends**: The workspace sends prompts, permission changes, approval verdicts and question answers over the session's command channel; the backend streams its events - turn start, text and thinking deltas, tool calls and results, the session id, approvals, questions, turn end, failure - back over an unbounded mpsc channel the UI task awaits.
- **Permission and question model → Agent backends**: Each backend takes the shared permission mode, approval request and question types and the input-summary helper, and maps the mode onto its own CLI's mechanism.

## Technology choices

| Topic | Choice | Rationale |
| --- | --- | --- |
| UI framework | GPUI 0.3.0 with gpui_platform (features font-kit, runtime_shaders, wayland, x11) | Zed's GPU UI framework; one window whose root view is the workspace, no web stack. |
| Async runtime | tokio with a lazily created multi-thread runtime of one worker per backend, and unbounded mpsc channels to the UI | Nothing calls block_on in production, so a current-thread runtime would stall; GPUI must never run CLI work on its main thread. |
| Agent integration | claude-codes async client for Claude Code, pi-codes for pi, and a hand-written Agent Client Protocol client over `agy acp` stdio | Three coding agents each with their own protocol, all driven as long-lived child processes. |
| Persistence | SQLite through rusqlite at ~/.multicoder/multicoder.db, written synchronously on the GPUI main thread | Single-row inserts and updates on a local file stay well under a frame budget, so the connection need not move off-thread. |
| Version control | Shell out to the `git` CLI for worktree add and remove, fetch and branch sync | The app needs real git worktrees; calling git avoids reimplementing ref and worktree bookkeeping. |
| Update delivery | ureq blocking HTTP plus sha2 and semver, run on dedicated threads | Only the GitHub release check, download, checksum and swap use HTTP, and that blocking I/O must stay off the GPUI main thread. |
| Markdown parsing | pulldown-cmark | It never fails, so half-written markdown from a streaming reply still parses into something sensible. |
| Text shaping | unicode-segmentation for grapheme-aware cursoring | The prompt's cursor moves by graphemes and converts between UTF-8 and UTF-16 offsets for the platform IME. |
| Packaging and releases | release-please over Conventional Commits, with GitHub Actions CI attaching platform archives and SHA256SUMS.txt to the release | Version bumps, changelog and tagging are automated, and the updater installs the assets CI publishes. |
| Testing | cargo test unit tests, #[ignore]d live tests against the real `claude`, `pi` and `agy` CLIs, and gpui's test-support harness behind the `test-support` feature | Live runs need signed-in CLIs and network, so they stay out of the ordinary build and test run. |

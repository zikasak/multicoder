# Authoring tests for the `app` surface

## What this surface is

The MultiCoder desktop app: `cargo build --release --locked` produces the
single binary `target/release/multicoder` (entry point `src/main.rs`). The
crate is **binary-only** — there is no `src/lib.rs`, so an integration test
cannot `use multicoder::...`. Every test here must **drive the built binary**
as a subprocess and assert on what it observes from outside: exit status,
stdout/stderr, files it creates (notably the SQLite store at
`$HOME/.multicoder/multicoder.db`), and processes it spawns.

## How tests run here

- The image is built with network access but runs **offline**: everything is
  compiled and fetched at build time. Do not `cargo fetch`/`cargo build` at
  test time; the runner uses the prebuilt `target/release/multicoder`.
- The container has **no display and no GPU**. Tests launch the app under a
  virtual X display (`Xvfb :99`) with `VK_ICD_FILENAMES` pointed at lavapipe
  (software Vulkan) — the same software-rendering path the README documents
  for Linux. `tests/app/smoke.sh` shows the full environment setup
  (`HOME`, `XDG_RUNTIME_DIR`, `DISPLAY`, `VK_ICD_FILENAMES`); copy it rather
  than reinventing it.
- Run the app with a **fresh, throwaway `HOME`** (a `mktemp -d`) so the store
  and `~/.multicoder/` state start empty and tests stay isolated.
- The app is a long-running event loop: start it in the background, poll with
  `kill -0`, assert liveness or file side effects within a bounded wait, then
  `kill` it. Never let a test hang the suite — bound every wait.
- The agent backends spawn the real `claude` / `pi` / `agy` CLIs on the first
  prompt; those are not installed here. Tests must not prompt an agent;
  startup, the empty workspace UI, the store and key bindings are all
  observable without any CLI.

## Conventions

- Test files live in `tests/app/` (glob `tests/app/**/*.sh`); the shell is
  the simplest fit since the runner drives a binary, but a Rust integration
  test at `tests/app/main.rs` that shells out to the binary is also fine.
- Write JUnit XML into `$REPORT_DIR` (default `/reports`), one `<testcase>`
  per assertion group, with a `<failure>` message that includes the tail of
  the app's log so failures are diagnosable. See `smoke.sh` for the exact
  format the platform expects.
- Exit non-zero if any test fails, after writing the XML.
- Keep the whole suite under a few minutes; the app takes a few seconds to
  open its window and settle.

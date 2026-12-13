//! Wires the [`claude-codes`](https://github.com/meawoppl/rust-code-agent-sdks)
//! async client into the app: one long-lived Claude Code session per
//! conversation, driven on a dedicated tokio runtime thread and streamed back
//! to the UI over channels.
//!
//! GPUI polls spawned futures on the main thread, so the CLI client never runs
//! there: the runtime's worker thread owns the session task and drives it
//! without any `block_on` from the app. The session task owns the
//! [`AsyncClient`] and pushes [`ClaudeEvent`]s through an unbounded channel;
//! the UI task awaits them with `recv().await`, which yields at await points
//! instead of blocking the main thread.
//!
//! Every session runs under an id the conversation stores, and the CLI
//! persists the session's transcript on disk under that id. A start after an
//! app restart — or after the process died mid-conversation — resumes the
//! id instead of beginning over, so the agent picks up with the history it
//! already has.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use claude_codes::io::{ContentDelta, StreamEvent};
use claude_codes::{
    AsyncClient, ClaudeCliBuilder, ClaudeModel, ClaudeOutput, EffortLevel, PermissionMode,
};
use tokio::sync::mpsc;
use uuid::Uuid;

/// What a conversation's Claude session streams back to the UI.
#[derive(Debug)]
pub enum ClaudeEvent {
    /// The session began answering a prompt; any previous turn's text is
    /// now final.
    TurnStart,
    /// Incremental assistant text for the turn in progress.
    Delta(String),
    /// The CLI finished the turn with its `result` frame.
    TurnDone,
    /// The session could not carry the turn; the UI shows this as an error.
    Failed(String),
}

/// A conversation's handle onto its Claude session. Cheap to clone: the
/// payload is a channel sender.
#[derive(Clone)]
pub struct ClaudeSession {
    /// Matches streamed events back to the conversation that owns them.
    pub id: usize,
    commands: mpsc::UnboundedSender<Command>,
}

/// What the UI asks of a running session. Both kinds share one channel so
/// they apply in the order they were sent: a permission change made while
/// a turn runs takes effect for the prompts queued after it, never for the
/// turn already underway.
enum Command {
    Prompt(String),
    AllowEdits(bool),
}

/// The CLI permission mode for the conversation's edit switch. With edits
/// allowed the CLI accepts file edits without asking; otherwise it runs in
/// its default mode, where — with no permission prompt wired up in
/// stream-json mode — every edit request is denied, so the agent can read
/// and answer but not change files. The mode is passed explicitly either
/// way, so a `defaultMode` in the user's Claude settings can't silently
/// grant more than the switch shows.
fn permission_mode(allow_edits: bool) -> PermissionMode {
    if allow_edits {
        PermissionMode::AcceptEdits
    } else {
        PermissionMode::Default
    }
}

impl ClaudeSession {
    /// Starts a session whose agent works in `workdir` on the given model
    /// and effort level; `None` leaves the CLI's default in place. The CLI
    /// process spawns lazily, on the first prompt. Returns the handle
    /// plus the event stream for the UI to listen on.
    ///
    /// `session_id` is the CLI session the conversation runs under: with
    /// `resume`, the CLI restores the transcript it persisted for that id —
    /// what a conversation does when it continues after a restart — and
    /// without it the id starts a fresh session, pinned so later starts can
    /// resume it. `allow_edits` is the conversation's edit switch; see
    /// [`permission_mode`].
    pub fn start(
        workdir: &Path,
        model: ClaudeModel,
        effort: Option<EffortLevel>,
        session_id: Uuid,
        resume: bool,
        allow_edits: bool,
    ) -> (Self, mpsc::UnboundedReceiver<ClaudeEvent>) {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (prompts_tx, prompts_rx) = mpsc::unbounded_channel();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let workdir = workdir.to_path_buf();
        let run = ClaudeRun {
            workdir,
            model,
            effort,
            allow_edits,
        };
        runtime().spawn(run_session(run, session_id, resume, prompts_rx, events_tx));
        (
            Self {
                id,
                commands: prompts_tx,
            },
            events_rx,
        )
    }

    /// Queues the next prompt. Prompts arriving while a turn is running wait
    /// in the channel; the session answers them in order.
    pub fn send(&self, text: &str) {
        let _ = self.commands.send(Command::Prompt(text.to_string()));
    }

    /// Flips the conversation's edit switch. The CLI fixes its permission
    /// mode at spawn, so a change stops the running process once the turn
    /// in progress ends; the next prompt respawns it, resuming the same
    /// session under the new mode, so the history carries over.
    pub fn set_allow_edits(&self, allow: bool) {
        let _ = self.commands.send(Command::AllowEdits(allow));
    }
}

/// What a Claude session spawns its CLI with.
struct ClaudeRun {
    workdir: PathBuf,
    model: ClaudeModel,
    effort: Option<EffortLevel>,
    allow_edits: bool,
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        // Multi-threaded, not current-thread: a current-thread runtime only
        // polls spawned tasks while a thread drives it with `block_on`, which
        // production never does — sessions would sit queued and unanswered.
        // Its worker threads drive `run_session` on their own.
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("could not start the Claude session runtime")
    })
}

/// Owns the session's CLI process for the conversation's lifetime. Ends —
/// and takes the process down with it — when the UI drops the conversation,
/// closing the prompt channel.
async fn run_session(
    mut run: ClaudeRun,
    session_id: Uuid,
    resume: bool,
    mut commands: mpsc::UnboundedReceiver<Command>,
    events: mpsc::UnboundedSender<ClaudeEvent>,
) {
    let mut session: Option<(AsyncClient, Uuid)> = None;
    // The session the next start should run: the caller's choice for the
    // first start, and — once one has succeeded — the same id resuming, so
    // a crash restarts on the conversation's own persisted history instead
    // of a blank one. `None` after a failed start, so the next prompt
    // begins a fresh session rather than retrying a broken one.
    let mut next_start = Some((session_id, resume));
    while let Some(command) = commands.recv().await {
        let prompt = match command {
            Command::Prompt(prompt) => prompt,
            Command::AllowEdits(allow) => {
                if allow != run.allow_edits {
                    run.allow_edits = allow;
                    // The mode is a spawn flag: stop the process so the
                    // next prompt respawns — resuming the same session —
                    // under the new one.
                    if let Some((client, _)) = session.take() {
                        let _ = client.shutdown().await;
                    }
                }
                continue;
            }
        };
        // Reuse the CLI when it is still alive; otherwise (re)start a
        // session, so a crash or a failed start doesn't silence the
        // conversation.
        let mut restart = true;
        if let Some((client, _)) = session.as_mut() {
            restart = !client.is_alive();
        }
        let (mut client, session_uuid) = if restart {
            let (session_id, resume) = next_start.unwrap_or_else(|| (Uuid::new_v4(), false));
            match start_client(&run, session_id, resume).await {
                Ok(session) => {
                    next_start = Some((session_id, true));
                    session
                }
                Err(err) => {
                    next_start = None;
                    let _ = events.send(ClaudeEvent::Failed(err));
                    continue;
                }
            }
        } else {
            session.take().expect("checked above")
        };

        let _ = events.send(ClaudeEvent::TurnStart);
        let healthy = run_turn(&mut client, session_uuid, &prompt, &events).await;
        if healthy {
            session = Some((client, session_uuid));
        }
        // Otherwise the client drops here and its `Drop` kills the CLI.
    }
    if let Some((client, _)) = session {
        let _ = client.shutdown().await;
    }
}

/// Spawns the CLI in `workdir` under `session_id`: resuming restores the
/// transcript the CLI persisted for that id, and a fresh start pins the id
/// so the session persists under it for later resumes. Returns the client
/// paired with the session id its turns are stamped with.
async fn start_client(
    run: &ClaudeRun,
    session_id: Uuid,
    resume: bool,
) -> Result<(AsyncClient, Uuid), String> {
    let workdir = run.workdir.as_path();
    if !workdir.exists() {
        return Err(format!(
            "Claude couldn't start: the folder {} doesn't exist.",
            workdir.display()
        ));
    }
    let mut builder = ClaudeCliBuilder::new()
        .working_directory(workdir)
        .include_partial_messages(true)
        .model(run.model.cli_arg())
        .permission_mode(permission_mode(run.allow_edits));
    if resume {
        builder = builder.resume(Some(session_id.to_string()));
    } else {
        builder = builder.session_id(session_id);
    }
    if let Some(level) = &run.effort {
        builder = builder.effort(level.clone());
    }
    match AsyncClient::from_builder(builder).await {
        Ok(client) => Ok((client, session_id)),
        Err(err) => Err(format!("Claude couldn't start: {err}")),
    }
}

/// Streams one turn's replies until the CLI's `result` frame. Returns whether
/// the session is still healthy afterwards.
///
/// Text arrives token by token as `stream_event` deltas. The complete
/// `assistant` frames that duplicate them — and carry subagent narration,
/// which doesn't stream — are skipped, so the live deltas are the only text
/// source. Tool activity is not shown yet.
async fn run_turn(
    client: &mut AsyncClient,
    session_uuid: Uuid,
    prompt: &str,
    events: &mpsc::UnboundedSender<ClaudeEvent>,
) -> bool {
    let mut stream = match client.query_stream_with_session(prompt, session_uuid).await {
        Ok(stream) => stream,
        Err(err) => {
            let _ = events.send(ClaudeEvent::Failed(format!(
                "Claude couldn't answer: {err}"
            )));
            return false;
        }
    };
    while let Some(output) = stream.next().await {
        match output {
            Ok(ClaudeOutput::StreamEvent(frame)) => {
                if let StreamEvent::ContentBlockDelta(delta) = &frame.event {
                    if let ContentDelta::Text(text) = &delta.delta {
                        let _ = events.send(ClaudeEvent::Delta(text.text.clone()));
                    }
                }
            }
            Ok(ClaudeOutput::Result(_)) => {
                let _ = events.send(ClaudeEvent::TurnDone);
                return true;
            }
            Ok(ClaudeOutput::Error(err)) => {
                let _ = events.send(ClaudeEvent::Failed(format!(
                    "Claude hit an error: {}",
                    err.error.message
                )));
                // The CLI still closes the turn; keep reading to its result.
            }
            Ok(_) => {}
            Err(err) => {
                let _ = events.send(ClaudeEvent::Failed(format!(
                    "Claude stopped answering: {err}"
                )));
                return false;
            }
        }
    }
    let _ = events.send(ClaudeEvent::Failed("The Claude session ended.".into()));
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Drives one prompt to its end on the session runtime and returns the
    /// streamed text. Panics when the turn fails or never completes.
    fn answer_one_turn(
        session: &ClaudeSession,
        events: &mut mpsc::UnboundedReceiver<ClaudeEvent>,
        prompt: &str,
    ) -> String {
        session.send(prompt);
        runtime().block_on(async {
            let mut text = String::new();
            let mut done = false;
            while let Some(event) = events.recv().await {
                match event {
                    ClaudeEvent::Delta(delta) => text.push_str(&delta),
                    ClaudeEvent::TurnDone => {
                        done = true;
                        break;
                    }
                    ClaudeEvent::Failed(err) => panic!("session failed: {err}"),
                    ClaudeEvent::TurnStart => {}
                }
            }
            assert!(done, "the turn never completed");
            text
        })
    }

    /// Live smoke test: drives one real turn against the installed Claude
    /// CLI (needs `claude` on PATH and a signed-in account). Run with:
    ///   cargo test -- --ignored
    #[test]
    #[ignore]
    fn session_answers_a_prompt() {
        let dir =
            std::env::temp_dir().join(format!("multicoder-claude-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (session, mut events) = ClaudeSession::start(
            &dir,
            ClaudeModel::Sonnet,
            None,
            Uuid::new_v4(),
            false,
            false,
        );
        let text = answer_one_turn(&session, &mut events, "Reply with exactly one word: pong");
        // Dropping the session closes the prompt channel; the task takes the
        // CLI down with it.
        drop(session);

        assert!(
            text.to_lowercase().contains("pong"),
            "no pong in the reply: {text:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live smoke test: a conversation continues after an app restart —
    /// restarting the session under the same id resumes the transcript the
    /// CLI persisted for it, so the agent remembers turns from before the
    /// restart. Run with:
    ///   cargo test -- --ignored
    #[test]
    #[ignore]
    fn session_resumes_after_restart() {
        let dir = std::env::temp_dir().join(format!(
            "multicoder-claude-resume-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let session_id = Uuid::new_v4();

        // The "first app run": teach the session a word.
        let (session, mut events) =
            ClaudeSession::start(&dir, ClaudeModel::Sonnet, None, session_id, false, false);
        let first = answer_one_turn(
            &session,
            &mut events,
            "Remember this secret word: durian. Reply with exactly: OK",
        );
        assert!(first.to_lowercase().contains("ok"), "first turn: {first:?}");
        // Dropping the session takes the CLI down, like an app restart.
        drop(session);

        // The "second app run": resume the same id and ask for recall —
        // only the CLI's persisted history can answer this.
        let (session, mut events) =
            ClaudeSession::start(&dir, ClaudeModel::Sonnet, None, session_id, true, false);
        let resumed = answer_one_turn(
            &session,
            &mut events,
            "What was the secret word I told you earlier? Reply with just that word.",
        );
        drop(session);

        assert!(
            resumed.to_lowercase().contains("durian"),
            "the resumed session forgot the word: {resumed:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

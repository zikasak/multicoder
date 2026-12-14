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
//!
//! Tool approvals use the CLI's stdio permission prompt: a call the
//! conversation's mode doesn't allow outright arrives as a `can_use_tool`
//! control request, goes to the UI as [`ClaudeEvent::Approval`], and the
//! turn waits for the user's answer.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use claude_codes::io::{ContentDelta, StreamEvent};
use claude_codes::{
    AsyncClient, ClaudeCliBuilder, ClaudeInput, ClaudeModel, ClaudeOutput, ControlRequestPayload,
    ControlResponse, EffortLevel, PermissionMode,
};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::permissions::{self, ApprovalRequest, Permissions};

/// What a conversation's Claude session streams back to the UI.
#[derive(Debug)]
pub enum ClaudeEvent {
    /// The session began answering a prompt; any previous turn's text is
    /// now final.
    TurnStart,
    /// Incremental assistant text for the turn in progress.
    Delta(String),
    /// A tool call waits for the user; answer with [`ClaudeSession::answer`].
    Approval(ApprovalRequest),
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
    /// Approval answers bypass the command queue: the turn waiting on one
    /// is what the queued commands wait behind.
    answers: mpsc::UnboundedSender<Answer>,
}

/// The user's verdict on an [`ApprovalRequest`], by its id.
struct Answer {
    id: String,
    allow: bool,
}

/// What the UI asks of a running session. Both kinds share one channel so
/// they apply in the order they were sent: a permission change made while
/// a turn runs takes effect for the prompts queued after it, never for the
/// turn already underway.
enum Command {
    Prompt(String),
    Permissions(Permissions),
}

/// The CLI permission mode for the conversation's mode. Whatever the CLI
/// doesn't allow outright — reads always are — comes back as an approval
/// request. The mode is passed explicitly, so a `defaultMode` in the user's
/// Claude settings can't silently grant more than the conversation shows.
fn permission_mode(permissions: Permissions) -> PermissionMode {
    match permissions {
        Permissions::Supervised => PermissionMode::Default,
        Permissions::AllowEdits => PermissionMode::AcceptEdits,
        Permissions::FullAccess => PermissionMode::BypassPermissions,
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
    /// resume it. `permissions` is the conversation's mode; see
    /// [`permission_mode`].
    pub fn start(
        workdir: &Path,
        model: ClaudeModel,
        effort: Option<EffortLevel>,
        session_id: Uuid,
        resume: bool,
        permissions: Permissions,
    ) -> (Self, mpsc::UnboundedReceiver<ClaudeEvent>) {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (prompts_tx, prompts_rx) = mpsc::unbounded_channel();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (answers_tx, answers_rx) = mpsc::unbounded_channel();
        let workdir = workdir.to_path_buf();
        let run = ClaudeRun {
            workdir,
            model,
            effort,
            permissions,
        };
        let channels = Channels {
            commands: prompts_rx,
            answers: answers_rx,
            events: events_tx,
        };
        runtime().spawn(run_session(run, session_id, resume, channels));
        (
            Self {
                id,
                commands: prompts_tx,
                answers: answers_tx,
            },
            events_rx,
        )
    }

    /// Queues the next prompt. Prompts arriving while a turn is running wait
    /// in the channel; the session answers them in order.
    pub fn send(&self, text: &str) {
        let _ = self.commands.send(Command::Prompt(text.to_string()));
    }

    /// Changes the conversation's permission mode. The CLI fixes its
    /// permission mode at spawn, so a change stops the running process once
    /// the turn in progress ends; the next prompt respawns it, resuming the
    /// same session under the new mode, so the history carries over.
    pub fn set_permissions(&self, permissions: Permissions) {
        let _ = self.commands.send(Command::Permissions(permissions));
    }

    /// Allows or denies the tool call behind an [`ClaudeEvent::Approval`].
    pub fn answer(&self, id: &str, allow: bool) {
        let _ = self.answers.send(Answer {
            id: id.to_string(),
            allow,
        });
    }
}

/// The session task's ends of the UI's channels.
struct Channels {
    commands: mpsc::UnboundedReceiver<Command>,
    answers: mpsc::UnboundedReceiver<Answer>,
    events: mpsc::UnboundedSender<ClaudeEvent>,
}

/// What a Claude session spawns its CLI with.
struct ClaudeRun {
    workdir: PathBuf,
    model: ClaudeModel,
    effort: Option<EffortLevel>,
    permissions: Permissions,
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
async fn run_session(mut run: ClaudeRun, session_id: Uuid, resume: bool, mut channels: Channels) {
    let mut session: Option<(AsyncClient, Uuid)> = None;
    // The session the next start should run: the caller's choice for the
    // first start, and — once one has succeeded — the same id resuming, so
    // a crash restarts on the conversation's own persisted history instead
    // of a blank one. `None` after a failed start, so the next prompt
    // begins a fresh session rather than retrying a broken one.
    let mut next_start = Some((session_id, resume));
    while let Some(command) = channels.commands.recv().await {
        let prompt = match command {
            Command::Prompt(prompt) => prompt,
            Command::Permissions(permissions) => {
                if permissions != run.permissions {
                    run.permissions = permissions;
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
                    let _ = channels.events.send(ClaudeEvent::Failed(err));
                    continue;
                }
            }
        } else {
            session.take().expect("checked above")
        };

        let _ = channels.events.send(ClaudeEvent::TurnStart);
        let healthy = run_turn(&mut client, session_uuid, &prompt, &mut channels).await;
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
        .permission_mode(permission_mode(run.permissions))
        .permission_prompt_tool("stdio");
    if resume {
        builder = builder.resume(Some(session_id.to_string()));
    } else {
        builder = builder.session_id(session_id);
    }
    if let Some(level) = &run.effort {
        builder = builder.effort(level.clone());
    }
    let mut client = AsyncClient::from_builder(builder)
        .await
        .map_err(|err| format!("Claude couldn't start: {err}"))?;
    client
        .enable_tool_approval()
        .await
        .map_err(|err| format!("Claude couldn't start: {err}"))?;
    Ok((client, session_id))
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
    channels: &mut Channels,
) -> bool {
    let events = &channels.events;
    if let Err(err) = client
        .send(&ClaudeInput::user_message(prompt, session_uuid))
        .await
    {
        let _ = events.send(ClaudeEvent::Failed(format!(
            "Claude couldn't answer: {err}"
        )));
        return false;
    }
    loop {
        match client.receive().await {
            Ok(ClaudeOutput::StreamEvent(frame)) => {
                if let StreamEvent::ContentBlockDelta(delta) = &frame.event
                    && let ContentDelta::Text(text) = &delta.delta
                {
                    let _ = events.send(ClaudeEvent::Delta(text.text.clone()));
                }
            }
            Ok(ClaudeOutput::ControlRequest(request)) => {
                let response = match &request.request {
                    // A non-blocking request reports a call that already
                    // ended; the CLI doesn't wait for an answer.
                    ControlRequestPayload::CanUseTool(call) if call.non_blocking == Some(true) => {
                        continue;
                    }
                    ControlRequestPayload::CanUseTool(call) => {
                        let approval = ApprovalRequest {
                            id: request.request_id.clone(),
                            title: format!("Claude wants to use {}", call.tool_name),
                            detail: permissions::describe_input(&call.input),
                        };
                        let _ = events.send(ClaudeEvent::Approval(approval));
                        // The CLI is blocked on this answer, so nothing
                        // else arrives on stdout while the user decides.
                        if await_answer(&mut channels.answers, &request.request_id).await {
                            call.allow(&request.request_id)
                        } else {
                            call.deny("The user denied this action.", &request.request_id)
                        }
                    }
                    _ => {
                        ControlResponse::error(&request.request_id, "Not supported by this client")
                    }
                };
                if let Err(err) = client.send_control_response(response).await {
                    let _ = events.send(ClaudeEvent::Failed(format!(
                        "Claude stopped answering: {err}"
                    )));
                    return false;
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
            Err(claude_codes::Error::ConnectionClosed) => {
                let _ = events.send(ClaudeEvent::Failed("The Claude session ended.".into()));
                return false;
            }
            Err(err) => {
                let _ = events.send(ClaudeEvent::Failed(format!(
                    "Claude stopped answering: {err}"
                )));
                return false;
            }
        }
    }
}

/// Waits for the user's answer to approval `id`. Answers to requests that
/// are no longer pending are dropped; a closed channel — the conversation
/// went away — denies.
async fn await_answer(answers: &mut mpsc::UnboundedReceiver<Answer>, id: &str) -> bool {
    while let Some(answer) = answers.recv().await {
        if answer.id == id {
            return answer.allow;
        }
    }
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
        answer_one_turn_deciding(session, events, prompt, false).0
    }

    /// Like [`answer_one_turn`], answering every approval with `allow` and
    /// returning the approvals the turn asked for alongside the text.
    fn answer_one_turn_deciding(
        session: &ClaudeSession,
        events: &mut mpsc::UnboundedReceiver<ClaudeEvent>,
        prompt: &str,
        allow: bool,
    ) -> (String, Vec<ApprovalRequest>) {
        session.send(prompt);
        runtime().block_on(async {
            let mut text = String::new();
            let mut approvals = Vec::new();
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
                    ClaudeEvent::Approval(request) => {
                        session.answer(&request.id, allow);
                        approvals.push(request);
                    }
                }
            }
            assert!(done, "the turn never completed");
            (text, approvals)
        })
    }

    /// Live test: a supervised session asks before running a command, and a
    /// denial keeps the command from running; under allow-edits a file write
    /// goes through unasked. Run with:
    ///   cargo test -- --ignored
    #[test]
    #[ignore]
    fn approvals_follow_the_permission_mode() {
        let dir = std::env::temp_dir().join(format!(
            "multicoder-claude-approval-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let (session, mut events) = ClaudeSession::start(
            &dir,
            ClaudeModel::Sonnet,
            None,
            Uuid::new_v4(),
            false,
            Permissions::Supervised,
        );
        let (_, approvals) = answer_one_turn_deciding(
            &session,
            &mut events,
            "Use the Bash tool to run exactly: touch denied.txt",
            false,
        );
        drop(session);
        assert!(
            approvals
                .iter()
                .any(|a| a.detail.contains("touch denied.txt")),
            "no approval asked for the command: {approvals:?}"
        );
        assert!(!dir.join("denied.txt").exists(), "a denied command ran");

        let (session, mut events) = ClaudeSession::start(
            &dir,
            ClaudeModel::Sonnet,
            None,
            Uuid::new_v4(),
            false,
            Permissions::AllowEdits,
        );
        let (_, approvals) = answer_one_turn_deciding(
            &session,
            &mut events,
            "Use the Write tool to create notes.txt containing the word hello.",
            false,
        );
        drop(session);
        assert!(approvals.is_empty(), "an edit asked first: {approvals:?}");
        assert!(dir.join("notes.txt").exists(), "the edit didn't run");

        let _ = std::fs::remove_dir_all(&dir);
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
            Permissions::Supervised,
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
        let (session, mut events) = ClaudeSession::start(
            &dir,
            ClaudeModel::Sonnet,
            None,
            session_id,
            false,
            Permissions::Supervised,
        );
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
        let (session, mut events) = ClaudeSession::start(
            &dir,
            ClaudeModel::Sonnet,
            None,
            session_id,
            true,
            Permissions::Supervised,
        );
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

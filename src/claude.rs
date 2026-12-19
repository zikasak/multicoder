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
//! Tool approvals follow the conversation's mode, not the user's Claude
//! permission rules: an allow rule would skip a prompt the mode requires, and
//! an ask rule would prompt where it requires none. So the app decides every
//! call itself ([`verdict`]) and makes the CLI carry that out: a `PreToolUse`
//! hook answers each call allow or ask — a hook's ask overrides allow rules —
//! and every prompt the CLI then raises arrives as a `can_use_tool` request,
//! which the app passes to the user as [`ClaudeEvent::Approval`] only when
//! its verdict is ask. Deny rules still apply in every mode.
//!
//! Questions: the `AskUserQuestion` tool raises its `can_use_tool` request
//! in every mode — a question is not an approval — and the app passes the
//! agent's questions to the user as [`ClaudeEvent::Question`], answering
//! the request with their picks through the CLI's answer contract.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use claude_codes::io::{ContentBlock, ContentDelta, StreamEvent, ToolResultContent};
use claude_codes::{
    AskUserQuestionInput, AsyncClient, ClaudeCliBuilder, ClaudeInput, ClaudeModel, ClaudeOutput,
    ControlRequest, ControlRequestPayload, ControlResponse, ControlResponsePayload, EffortLevel,
    InitializeRequest, PermissionMode, ToolPermissionRequest,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::permissions::{self, ApprovalRequest, Permissions};
use crate::questions::{Question, QuestionOption, QuestionRequest};

/// What a conversation's Claude session streams back to the UI.
#[derive(Debug)]
pub enum ClaudeEvent {
    /// The session began answering a prompt; any previous turn's text is
    /// now final.
    TurnStart,
    /// Incremental assistant text for the turn in progress.
    Delta(String),
    /// Incremental thinking text for the turn in progress.
    Thinking(String),
    /// The agent invoked a tool: its id, the tool's name, and a readable
    /// summary of the call's input. Tool calls arrive where they happen in
    /// the turn, so blocks of any kind keep the order the agent produced
    /// them in.
    Tool {
        id: String,
        name: String,
        detail: String,
    },
    /// The result of a tool call, by the call's id; a failed call marks
    /// `is_error`.
    ToolResult {
        id: String,
        text: String,
        is_error: bool,
    },
    /// The model the CLI is really running, as its first response names
    /// it: the selected alias resolved to a concrete model.
    Model(String),
    /// A tool call waits for the user; answer with [`ClaudeSession::answer`].
    Approval(ApprovalRequest),
    /// The agent asked the user a question mid-turn; answer it with
    /// [`ClaudeSession::answer_question`], or skip it with
    /// [`ClaudeSession::skip_question`].
    Question(QuestionRequest),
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
    /// Dropped with the last clone, which ends the session at once: even
    /// mid-turn, so a deleted conversation's agent stops touching its folder.
    _stop: Arc<oneshot::Sender<()>>,
}

/// The user's reply to a pending approval or question, by its id.
struct Answer {
    id: String,
    reply: Reply,
}

/// What the user decided about a pending approval or question.
enum Reply {
    /// The verdict on a tool approval: allow or deny.
    Decision(bool),
    /// The answers to a question, one per question, in the order the agent
    /// asked them.
    Answered(Vec<String>),
    /// The user skipped the question.
    Skipped,
}

/// What the UI asks of a running session. Both kinds share one channel so
/// they apply in the order they were sent: a permission change made while
/// a turn runs takes effect for the prompts queued after it, never for the
/// turn already underway.
enum Command {
    Prompt(String),
    Permissions(Permissions),
}

/// The CLI permission mode closest to the conversation's mode, so the CLI's
/// own checks agree with [`verdict`] as far as they reach. Passed
/// explicitly, so a `defaultMode` in the user's Claude settings doesn't
/// apply either.
fn permission_mode(permissions: Permissions) -> PermissionMode {
    match permissions {
        Permissions::Supervised => PermissionMode::Default,
        Permissions::AllowEdits => PermissionMode::AcceptEdits,
        Permissions::FullAccess => PermissionMode::BypassPermissions,
    }
}

/// Claude Code tools that only read, or only reach other tools that are
/// checked on their own (`Task` and `Agent` run subagents whose calls come
/// through the same hook).
const READ_TOOLS: &[&str] = &[
    "Read",
    "Glob",
    "Grep",
    "LS",
    "NotebookRead",
    "TodoWrite",
    "Task",
    "Agent",
    "ToolSearch",
    "BashOutput",
    "TaskOutput",
    "ListMcpResourcesTool",
    "ReadMcpResourceTool",
];

/// Claude Code tools that edit files, with the input field naming the file.
const EDIT_TOOLS: &[(&str, &str)] = &[
    ("Edit", "file_path"),
    ("MultiEdit", "file_path"),
    ("Write", "file_path"),
    ("NotebookEdit", "notebook_path"),
];

/// Whether a tool call may run unasked under the conversation's mode.
#[derive(Debug, PartialEq)]
enum Verdict {
    Allow,
    Ask,
}

/// Decides a tool call by the conversation's mode alone. Allowed edits are
/// limited to files inside `workdir`, as Claude's own accept-edits mode
/// limits them.
fn verdict(permissions: Permissions, tool: &str, input: &Value, workdir: &Path) -> Verdict {
    if permissions == Permissions::FullAccess || READ_TOOLS.contains(&tool) {
        return Verdict::Allow;
    }
    if permissions == Permissions::AllowEdits
        && let Some((_, field)) = EDIT_TOOLS.iter().find(|(name, _)| *name == tool)
        && let Some(path) = input.get(*field).and_then(Value::as_str)
        && is_inside(Path::new(path), workdir)
    {
        return Verdict::Allow;
    }
    Verdict::Ask
}

/// Whether absolute `path` lies inside `dir`, also through `dir`'s
/// canonical form (`/tmp` is `/private/tmp` on macOS). Paths that climb
/// with `..` never count.
fn is_inside(path: &Path, dir: &Path) -> bool {
    use std::path::Component;
    if !path.is_absolute() || path.components().any(|c| c == Component::ParentDir) {
        return false;
    }
    path.starts_with(dir) || dir.canonicalize().is_ok_and(|dir| path.starts_with(dir))
}

/// The id the session's `PreToolUse` hook is registered under.
const PRE_TOOL_USE_HOOK: &str = "multicoder-pre-tool-use";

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
        let (stop_tx, stop_rx) = oneshot::channel();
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
        runtime().spawn(async move {
            // Losing the race drops the session's client, whose `Drop` kills the CLI.
            tokio::select! {
                () = run_session(run, session_id, resume, channels) => {}
                _ = stop_rx => {}
            }
        });
        (
            Self {
                id,
                commands: prompts_tx,
                answers: answers_tx,
                _stop: Arc::new(stop_tx),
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
        self.send_answer(id, Reply::Decision(allow));
    }

    /// Answers the questions behind a [`ClaudeEvent::Question`], one answer
    /// per question, in the order the agent asked them.
    pub fn answer_question(&self, id: &str, answers: Vec<String>) {
        self.send_answer(id, Reply::Answered(answers));
    }

    /// Skips the questions behind a [`ClaudeEvent::Question`]; the agent
    /// sees the skip as the tool's result.
    pub fn skip_question(&self, id: &str) {
        self.send_answer(id, Reply::Skipped);
    }

    fn send_answer(&self, id: &str, reply: Reply) {
        let _ = self.answers.send(Answer {
            id: id.to_string(),
            reply,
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
        let healthy = run_turn(&mut client, session_uuid, &prompt, &run, &mut channels).await;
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
///
/// The CLI withholds thinking text unless asked for it — its default
/// `thinking.display` is `"updates"`, which streams only token estimates —
/// so the spawn requests `"summarized"`. A CLI old enough not to know the
/// flag rejects it and dies before the handshake; the spawn is then retried
/// once without it, and those CLIs simply run without thinking text.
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
    let mut last_err = None;
    for thinking_display in [true, false] {
        match spawn_client(run, session_id, resume, thinking_display).await {
            Ok(session) => return Ok(session),
            Err(err) => last_err = Some(err),
        }
    }
    Err(last_err.expect("the loop ran at least once"))
}

/// Builds the CLI command, spawns it, and completes the handshake.
/// `thinking_display` asks for the summarized thinking text the UI streams;
/// see [`start_client`] for the fallback when the CLI refuses the flag.
async fn spawn_client(
    run: &ClaudeRun,
    session_id: Uuid,
    resume: bool,
    thinking_display: bool,
) -> Result<(AsyncClient, Uuid), String> {
    let mut builder = ClaudeCliBuilder::new()
        .working_directory(run.workdir.as_path())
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
    // The builder has no flag for the thinking display, so it rides along
    // on the command the builder assembles.
    let mut command = builder
        .build_command()
        .map_err(|err| format!("Claude couldn't start: {err}"))?;
    if thinking_display {
        command.arg("--thinking-display").arg("summarized");
    }
    let child = command
        .spawn()
        .map_err(|err| format!("Claude couldn't start: {err}"))?;
    let mut client =
        AsyncClient::new(child).map_err(|err| format!("Claude couldn't start: {err}"))?;
    initialize(&mut client)
        .await
        .map_err(|err| format!("Claude couldn't start: {err}"))?;
    Ok((client, session_id))
}

/// The control protocol handshake, registering the `PreToolUse` hook for
/// every tool. `AsyncClient::enable_tool_approval` does the same handshake
/// but can't register hooks.
async fn initialize(client: &mut AsyncClient) -> Result<(), String> {
    let request_id = format!("init-{}", Uuid::new_v4());
    let hooks = json!({
        "PreToolUse": [{"matcher": null, "hookCallbackIds": [PRE_TOOL_USE_HOOK]}],
    });
    client
        .send(&ClaudeInput::ControlRequest(ControlRequest {
            request_id: request_id.clone(),
            request: ControlRequestPayload::Initialize(InitializeRequest { hooks: Some(hooks) }),
        }))
        .await
        .map_err(|err| err.to_string())?;
    loop {
        if let ClaudeOutput::ControlResponse(response) =
            client.receive().await.map_err(|err| err.to_string())?
        {
            match response.response {
                ControlResponsePayload::Success { request_id: id, .. } if id == request_id => {
                    return Ok(());
                }
                ControlResponsePayload::Error {
                    request_id: id,
                    error,
                } if id == request_id => {
                    return Err(error);
                }
                _ => {}
            }
        }
    }
}

/// Streams one turn's replies until the CLI's `result` frame. Returns whether
/// the session is still healthy afterwards.
///
/// Text and thinking arrive token by token as `stream_event` deltas, and the
/// complete `assistant` frames that duplicate them are skipped — but a tool
/// call's frame is its source: it carries the call's full input, where the
/// stream events start the block with an empty one, and it arrives where the
/// call happens in the turn, so calls keep the order the agent produced them
/// in. Results arrive as [`ClaudeEvent::ToolResult`] where the CLI echoes
/// them back as user messages.
async fn run_turn(
    client: &mut AsyncClient,
    session_uuid: Uuid,
    prompt: &str,
    run: &ClaudeRun,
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
                // A subagent's frames carry a parent tool use id; the
                // conversation shows only its own agent's stream. (The CLI
                // omits subagent text and thinking by default, so this
                // guard holds the line if that ever changes.)
                if frame.parent_tool_use_id.is_some() {
                    continue;
                }
                match &frame.event {
                    StreamEvent::MessageStart(start) => {
                        if let Some(model) = &start.message.model {
                            let _ = events.send(ClaudeEvent::Model(model.clone()));
                        }
                    }
                    StreamEvent::ContentBlockDelta(delta) => match &delta.delta {
                        ContentDelta::Text(text) => {
                            let _ = events.send(ClaudeEvent::Delta(text.text.clone()));
                        }
                        // In the CLI's default `updates` display the
                        // thinking text is empty; the spawn asks for
                        // `summarized` so real text streams here.
                        ContentDelta::Thinking(thinking) if !thinking.thinking.is_empty() => {
                            let _ = events.send(ClaudeEvent::Thinking(thinking.thinking.clone()));
                        }
                        _ => {}
                    },
                    _ => {}
                }
            }
            Ok(ClaudeOutput::ControlRequest(request)) => {
                let response = match &request.request {
                    // A non-blocking request reports a call that already
                    // ended; the CLI doesn't wait for an answer.
                    ControlRequestPayload::CanUseTool(call) if call.non_blocking == Some(true) => {
                        continue;
                    }
                    ControlRequestPayload::HookCallback(hook) => ControlResponse::success(
                        &request.request_id,
                        pre_tool_use(run, &hook.input),
                    ),
                    ControlRequestPayload::CanUseTool(call)
                        if call.tool_name == "AskUserQuestion" =>
                    {
                        // A question is not an approval: the answers are the
                        // tool's result, so they go back keyed onto the
                        // questions rather than as a bare allow.
                        ask_user_question(call, &request.request_id, events, &mut channels.answers)
                            .await
                    }
                    // A prompt the mode doesn't call for, raised by an ask
                    // rule or the CLI's own checks: the mode wins.
                    ControlRequestPayload::CanUseTool(call)
                        if verdict(run.permissions, &call.tool_name, &call.input, &run.workdir)
                            == Verdict::Allow =>
                    {
                        call.allow(&request.request_id)
                    }
                    ControlRequestPayload::CanUseTool(call) => {
                        ask_approval(call, &request.request_id, events, &mut channels.answers).await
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
            Ok(ClaudeOutput::Assistant(message)) => {
                // A subagent's calls are its own work and stay out of the
                // conversation's stream.
                if message.parent_tool_use_id.is_some() {
                    continue;
                }
                for block in &message.message.content {
                    if let ContentBlock::ToolUse(tool) = block {
                        let _ = events.send(ClaudeEvent::Tool {
                            id: tool.id.clone(),
                            name: tool.name.clone(),
                            detail: permissions::describe_input(&tool.input),
                        });
                    }
                }
            }
            Ok(ClaudeOutput::User(message)) => {
                // The CLI echoes tool results back as user messages; a
                // subagent's stay out of this conversation's stream.
                if message.parent_tool_use_id.is_some() {
                    continue;
                }
                for block in &message.message.content {
                    if let ContentBlock::ToolResult(result) = block {
                        let _ = events.send(ClaudeEvent::ToolResult {
                            id: result.tool_use_id.clone(),
                            text: tool_result_text(&result.content),
                            is_error: result.is_error.unwrap_or(false),
                        });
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

/// A tool result's content as text: the text as it is, structured parts
/// joined, and nothing for an empty result.
fn tool_result_text(content: &Option<ToolResultContent>) -> String {
    match content {
        Some(ToolResultContent::Text(text)) => text.clone(),
        Some(ToolResultContent::Structured(parts)) => parts
            .iter()
            .map(|part| match part.get("text").and_then(Value::as_str) {
                Some(text) => text.to_string(),
                None => part.to_string(),
            })
            .collect::<Vec<_>>()
            .join("\n"),
        None => String::new(),
    }
}

/// The hook's answer for a tool call: allow what [`verdict`] allows — which
/// overrides the CLI's own prompts, though not ask or deny rules — and ask
/// for the rest, which overrides allow rules and lands in `can_use_tool`.
fn pre_tool_use(run: &ClaudeRun, input: &Value) -> Value {
    let tool = input
        .get("tool_name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let tool_input = input.get("tool_input").unwrap_or(&Value::Null);
    let decision = match verdict(run.permissions, tool, tool_input, &run.workdir) {
        Verdict::Allow => "allow",
        Verdict::Ask => "ask",
    };
    json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": decision,
            "permissionDecisionReason": format!("MultiCoder: {}", run.permissions.label()),
        },
    })
}

/// Puts a tool call the agent is waiting on to the user as an approval, and
/// answers the call with their verdict. The CLI holds the call until the
/// answer; other requests wait unread on stdout meanwhile.
async fn ask_approval(
    call: &ToolPermissionRequest,
    request_id: &str,
    events: &mpsc::UnboundedSender<ClaudeEvent>,
    answers: &mut mpsc::UnboundedReceiver<Answer>,
) -> ControlResponse {
    let approval = ApprovalRequest {
        id: request_id.to_string(),
        title: format!("Claude wants to use {}", call.tool_name),
        detail: permissions::describe_input(&call.input),
    };
    let _ = events.send(ClaudeEvent::Approval(approval));
    if let Reply::Decision(true) = await_answer(answers, request_id).await {
        call.allow(request_id)
    } else {
        call.deny("The user denied this action.", request_id)
    }
}

/// Answers an `AskUserQuestion` ask: the agent's questions go to the user as
/// a [`ClaudeEvent::Question`], and their answers go back through the typed
/// helper, which preserves the questions array the CLI's wire contract
/// requires. An input that doesn't parse falls back to a plain approval.
async fn ask_user_question(
    call: &ToolPermissionRequest,
    request_id: &str,
    events: &mpsc::UnboundedSender<ClaudeEvent>,
    answers: &mut mpsc::UnboundedReceiver<Answer>,
) -> ControlResponse {
    let Ok(parsed) = serde_json::from_value::<AskUserQuestionInput>(call.input.clone()) else {
        return ask_approval(call, request_id, events, answers).await;
    };
    let request = QuestionRequest {
        id: request_id.to_string(),
        questions: parsed
            .questions
            .iter()
            .map(|question| Question {
                question: question.question.clone(),
                header: question.header.clone(),
                options: question
                    .options
                    .iter()
                    .map(|option| QuestionOption {
                        label: option.label.clone(),
                        description: option.description.clone(),
                    })
                    .collect(),
                multi_select: question.multi_select,
            })
            .collect(),
    };
    let _ = events.send(ClaudeEvent::Question(request));
    match await_answer(answers, request_id).await {
        Reply::Answered(values) => {
            let by_index: HashMap<usize, String> = values.into_iter().enumerate().collect();
            match call.answer_questions(&by_index, request_id) {
                Ok(response) => response,
                Err(err) => call.deny(format!("The answer couldn't be sent: {err}"), request_id),
            }
        }
        _ => call.deny("The user skipped this question.", request_id),
    }
}

/// Waits for the user's answer to approval or question `id`. Answers to
/// requests that are no longer pending are dropped; a closed channel — the
/// conversation went away — reads as a skip, which denies.
async fn await_answer(answers: &mut mpsc::UnboundedReceiver<Answer>, id: &str) -> Reply {
    while let Some(answer) = answers.recv().await {
        if answer.id == id {
            return answer.reply;
        }
    }
    Reply::Skipped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verdict_follows_the_mode() {
        let workdir = Path::new("/work/app");
        let inside = json!({"file_path": "/work/app/src/main.rs"});
        let outside = json!({"file_path": "/etc/hosts"});
        let climbing = json!({"file_path": "/work/app/../other/x.rs"});
        let command = json!({"command": "ls"});
        use Permissions::*;
        use Verdict::*;
        let cases = [
            (Supervised, "Read", &outside, Allow),
            (Supervised, "Edit", &inside, Ask),
            (Supervised, "Bash", &command, Ask),
            (AllowEdits, "Write", &inside, Allow),
            (AllowEdits, "Edit", &outside, Ask),
            (AllowEdits, "Edit", &climbing, Ask),
            (AllowEdits, "Bash", &command, Ask),
            (AllowEdits, "mcp__server__tool", &command, Ask),
            (FullAccess, "Bash", &command, Allow),
            (FullAccess, "Edit", &outside, Allow),
        ];
        for (permissions, tool, input, expected) in cases {
            assert_eq!(
                verdict(permissions, tool, input, workdir),
                expected,
                "{permissions:?} {tool} {input}"
            );
        }
    }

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
                    ClaudeEvent::TurnStart
                    | ClaudeEvent::Thinking(_)
                    | ClaudeEvent::Tool { .. }
                    | ClaudeEvent::ToolResult { .. }
                    | ClaudeEvent::Model(_) => {}
                    ClaudeEvent::Approval(request) => {
                        session.answer(&request.id, allow);
                        approvals.push(request);
                    }
                    ClaudeEvent::Question(request) => session.skip_question(&request.id),
                }
            }
            assert!(done, "the turn never completed");
            (text, approvals)
        })
    }

    /// Live test: a supervised session asks before running a command, and a
    /// denial keeps it from running; under allow-edits a file write goes
    /// through unasked even though a project ask rule covers it. (Claude
    /// ignores project allow rules in an untrusted folder like this one, so
    /// the allow-rule side can't be set up here.) Run with:
    ///   cargo test -- --ignored
    #[test]
    #[ignore]
    fn approvals_follow_the_permission_mode() {
        let dir = std::env::temp_dir().join(format!(
            "multicoder-claude-approval-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join(".claude")).unwrap();
        std::fs::write(
            dir.join(".claude/settings.json"),
            r#"{"permissions": {"ask": ["Write"]}}"#,
        )
        .unwrap();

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

    /// Live test: the agent's `AskUserQuestion` ask reaches the conversation
    /// as a question carrying the agent's options, and the user's pick goes
    /// back as the answer the agent reads and names in its reply. Needs
    /// `claude` on PATH and a signed-in account. Run with:
    ///   cargo test -- --ignored
    #[test]
    #[ignore]
    fn session_answers_a_question() {
        let dir = std::env::temp_dir().join(format!(
            "multicoder-claude-question-test-{}",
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
        session.send(
            "Invoke the AskUserQuestion tool exactly once with this exact payload:\n\
             questions = [{ question: 'Which color do you prefer?', header: 'Color', \
             options: [{label: 'Red', description: 'A warm color'}, {label: 'Blue', description: 'A cool color'}], multiSelect: false }]\n\
             After you receive my answer, reply with exactly one sentence that names the color I picked.",
        );
        let (text, question) = runtime().block_on(async {
            let mut text = String::new();
            let mut question = None;
            let mut done = false;
            while let Some(event) = events.recv().await {
                match event {
                    ClaudeEvent::Delta(delta) => text.push_str(&delta),
                    ClaudeEvent::TurnDone => {
                        done = true;
                        break;
                    }
                    ClaudeEvent::Failed(err) => panic!("session failed: {err}"),
                    ClaudeEvent::Question(request) => {
                        session.answer_question(&request.id, vec!["Blue".to_string()]);
                        question = Some(request);
                    }
                    _ => {}
                }
            }
            assert!(done, "the turn never completed");
            (text, question)
        });
        drop(session);

        let question = question.expect("the agent never asked");
        assert_eq!(question.questions.len(), 1);
        let asked = &question.questions[0];
        assert_eq!(asked.question, "Which color do you prefer?");
        assert_eq!(asked.header, "Color");
        assert!(!asked.multi_select);
        let labels: Vec<&str> = asked.options.iter().map(|o| o.label.as_str()).collect();
        assert_eq!(labels, ["Red", "Blue"]);
        assert!(
            text.to_lowercase().contains("blue"),
            "the agent never saw the answer: {text:?}"
        );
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

//! Wires the [`pi-codes`](https://github.com/meawoppl/rust-code-agent-sdks)
//! async RPC client into the app: one long-lived `pi --mode rpc` session
//! per conversation, driven on a dedicated tokio runtime thread and
//! streamed back to the UI over channels.
//!
//! Mirrors [`crate::claude`]: the runtime's worker thread owns the session
//! task, which drives the [`PiRpcClient`] without any `block_on` from the
//! app and pushes [`PiEvent`]s through an unbounded channel; the UI task
//! awaits them with `recv().await`. The session keeps its pi process alive
//! between prompts, and pi persists the session on disk under the
//! conversation's id: a start after an app restart — or after the process
//! died — resumes that id, so the agent picks up with the history it
//! already has instead of beginning over.
//!
//! pi runs every tool unasked, so tool approvals come from a small extension
//! the app loads into each session ([`PERMISSIONS_EXTENSION`]): it gates the
//! calls the conversation's mode doesn't allow with `ctx.ui.confirm`, which
//! RPC mode forwards as an `extension_ui_request`. Answering one means
//! writing to pi's stdin without waiting for a command response, which
//! [`PiRpcClient`] can't do, so sessions drive pi through [`PiProcess`].
//!
//! Questions: the same extension registers an `ask_user` tool the agent can
//! call mid-turn; the tool opens a `ctx.ui.select` or `ctx.ui.input`
//! dialog, which RPC mode forwards the same way. The app shows it as a
//! [`PiEvent::Question`] and answers it with the user's pick, which becomes
//! the tool's result the agent reads.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use pi_codes::PiEvent as PiFrame;
use pi_codes::{
    InputDisposition, Mode, PiCliBuilder, PiMessage, PiRpcClient, RpcCommand, RpcResponse,
};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot};

use crate::permissions::{self, ApprovalRequest, Permissions};
use crate::questions::{Question, QuestionOption, QuestionRequest};

// The provider and model a pi conversation runs on come from the CLI's
// catalog via the picker; nothing is pinned in code, so a conversation with
// no choice runs on pi's own default.

/// A model pi can run, as listed by the CLI's catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct PiModel {
    /// The provider serving the model, e.g. `omlx` or `anthropic`.
    pub provider: String,
    /// The model's id, passed to `pi --model`.
    pub id: String,
    /// The model's display name.
    pub name: String,
    /// Whether the model reasons, and so accepts thinking levels.
    pub reasoning: bool,
}

/// Lists the models pi can run across its configured providers. Spawns a
/// transient `pi --mode rpc` session just to ask, then shuts it down; the
/// conversation sessions never see it. The probe runs on the session runtime
/// — spawning the CLI needs a tokio reactor — so this returns a receiver the
/// UI awaits rather than running the work inline.
pub fn list_models() -> mpsc::UnboundedReceiver<Result<Vec<PiModel>, String>> {
    let (results_tx, results_rx) = mpsc::unbounded_channel();
    runtime().spawn(async move {
        let _ = results_tx.send(fetch_models().await);
    });
    results_rx
}

/// Asks the pi CLI for its model catalog on a transient RPC session.
async fn fetch_models() -> Result<Vec<PiModel>, String> {
    let workdir = probe_dir();
    let builder = PiCliBuilder::new()
        .no_session(true)
        .working_directory(workdir.as_path());
    let mut client = PiRpcClient::spawn(builder)
        .await
        .map_err(|err| format!("pi couldn't list models: {err}"))?;
    let resp = client
        .request(RpcCommand::GetAvailableModels { id: None })
        .await
        .map_err(|err| format!("pi couldn't list models: {err}"))?;
    if !resp.success {
        let _ = client.shutdown().await;
        return Err(format!(
            "pi couldn't list models: {}",
            resp.error.unwrap_or_else(|| resp.command.clone())
        ));
    }
    let models = resp
        .data
        .as_ref()
        .and_then(|data| data.get("models"))
        .and_then(Value::as_array)
        .map(|models| {
            models
                .iter()
                .filter_map(|model| {
                    Some(PiModel {
                        provider: model.get("provider")?.as_str()?.to_string(),
                        id: model.get("id")?.as_str()?.to_string(),
                        name: model.get("name")?.as_str()?.to_string(),
                        reasoning: model
                            .get("reasoning")
                            .and_then(Value::as_bool)
                            .unwrap_or(false),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    let _ = client.shutdown().await;
    Ok(models)
}

/// An empty working directory for the catalog probe. Running pi in `~` made
/// it scan privacy-protected folders and trigger macOS TCC prompts.
fn probe_dir() -> PathBuf {
    std::env::home_dir()
        .map(|home| home.join(".multicoder").join("pi-probe"))
        .filter(|dir| std::fs::create_dir_all(dir).is_ok())
        .unwrap_or_else(std::env::temp_dir)
}

/// What a conversation's pi session streams back to the UI.
#[derive(Debug)]
pub enum PiEvent {
    /// The session began answering a prompt; any previous turn's text is
    /// now final.
    TurnStart,
    /// Incremental assistant text for the turn in progress.
    Delta(String),
    /// Incremental thinking text for the turn in progress.
    Thinking(String),
    /// The agent invoked a tool: its id, the tool's name, and a readable
    /// summary of the call's arguments. Tool calls arrive where their
    /// execution starts, so blocks of any kind keep the order the agent
    /// produced them in.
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
    /// A tool call waits for the user; answer with [`PiSession::answer`].
    Approval(ApprovalRequest),
    /// The agent asked the user a question mid-turn; answer it with
    /// [`PiSession::answer_question`], or skip it with
    /// [`PiSession::skip_question`].
    Question(QuestionRequest),
    /// The CLI finished the turn with its `agent_end` event.
    TurnDone,
    /// The session could not carry the turn; the UI shows this as an error.
    Failed(String),
}

/// A conversation's handle onto its pi session. Cheap to clone: the
/// payload is a channel sender.
#[derive(Clone)]
pub struct PiSession {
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

/// Builds before permission modes excluded pi's file-writing tools from
/// sessions that couldn't edit, and a resumed session starts from the tools
/// it last had, so every start adds them back explicitly.
const EDIT_TOOLS_ADDED: &str = "+edit,+write";

/// The permission gate loaded into every session; see the module docs.
const PERMISSIONS_EXTENSION: &str = include_str!("pi_permissions.ts");

/// Writes [`PERMISSIONS_EXTENSION`] where pi can load it from, refreshing a
/// copy an older build left behind.
fn permissions_extension_path() -> Result<PathBuf, String> {
    let dir = std::env::home_dir()
        .map(|home| home.join(".multicoder").join("pi"))
        .unwrap_or_else(|| std::env::temp_dir().join("multicoder-pi"));
    let path = dir.join("permissions.ts");
    if std::fs::read_to_string(&path).ok().as_deref() != Some(PERMISSIONS_EXTENSION) {
        std::fs::create_dir_all(&dir)
            .and_then(|()| std::fs::write(&path, PERMISSIONS_EXTENSION))
            .map_err(|err| format!("pi couldn't start: can't write {}: {err}", path.display()))?;
    }
    Ok(path)
}

impl PiSession {
    /// Starts a session whose agent works in `workdir`, at the given pi
    /// thinking level. With no provider and model pair the CLI resolves its
    /// own default; the picker normally passes both. The CLI process spawns
    /// lazily, on the first prompt. Returns the handle plus the event stream
    /// for the UI to listen on.
    ///
    /// `session_id` is the pi session the conversation runs under: pi uses
    /// the id's existing session when there is one — what a conversation
    /// does when it continues after a restart — and creates it otherwise,
    /// persisting the transcript under it for later resumes.
    ///
    /// `permissions` is the conversation's mode, enforced by the
    /// session's permission extension.
    pub fn start(
        workdir: &Path,
        provider: Option<&str>,
        model: Option<&str>,
        thinking: &str,
        session_id: &str,
        permissions: Permissions,
    ) -> (Self, mpsc::UnboundedReceiver<PiEvent>) {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (prompts_tx, prompts_rx) = mpsc::unbounded_channel();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (answers_tx, answers_rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        let workdir = workdir.to_path_buf();
        let provider = provider.map(str::to_string);
        let model = model.map(str::to_string);
        let thinking = thinking.to_string();
        let session_id = session_id.to_string();
        let run = PiRun {
            workdir,
            provider,
            model,
            thinking,
            session_id,
            permissions,
        };
        let channels = Channels {
            commands: prompts_rx,
            answers: answers_rx,
            events: events_tx,
        };
        runtime().spawn(async move {
            // Losing the race drops the session's process, killed on drop.
            tokio::select! {
                () = run_session(run, channels) => {}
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

    /// Changes the conversation's permission mode. The extension reads it
    /// at spawn, so a change stops the running process once the turn in
    /// progress ends; the next prompt respawns it on the same session id,
    /// so the history carries over under the new mode.
    pub fn set_permissions(&self, permissions: Permissions) {
        let _ = self.commands.send(Command::Permissions(permissions));
    }

    /// Allows or denies the tool call behind a [`PiEvent::Approval`].
    pub fn answer(&self, id: &str, allow: bool) {
        self.send_answer(id, Reply::Decision(allow));
    }

    /// Answers the question behind a [`PiEvent::Question`]; a pi question
    /// carries one, so the answer is its single value.
    pub fn answer_question(&self, id: &str, answers: Vec<String>) {
        self.send_answer(id, Reply::Answered(answers));
    }

    /// Skips the question behind a [`PiEvent::Question`]; the agent sees
    /// the skip as the tool's result.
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
    events: mpsc::UnboundedSender<PiEvent>,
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
            .expect("could not start the pi session runtime")
    })
}

/// How a turn ended, and what that means for the session's process.
enum Turn {
    /// The turn ran to `agent_end`; the process is still usable.
    Done,
    /// The prompt was never accepted — the process had died or refused the
    /// command — and nothing streamed, so the caller may retry on a fresh
    /// process. Carries the failure for the UI if the retry fails too.
    NotAccepted(String),
    /// The turn broke mid-stream after output was already emitted; the
    /// process is gone. Carries the failure for the UI.
    Broken(String),
}

/// What a pi session runs as: the folder its agent works in, the model
/// that drives it, the session id its transcript persists under, and
/// what its agent may do unasked.
struct PiRun {
    workdir: PathBuf,
    provider: Option<String>,
    model: Option<String>,
    thinking: String,
    session_id: String,
    permissions: Permissions,
}

impl PiRun {
    /// Spawns `pi --mode rpc` for this run, under `session_id`. pi persists
    /// the session on disk under that id, so a spawn after an app restart —
    /// or after the process died — resumes the conversation's history
    /// instead of beginning over.
    async fn start_client(&self) -> Result<PiProcess, String> {
        if !self.workdir.exists() {
            return Err(format!(
                "pi couldn't start: the folder {} doesn't exist.",
                self.workdir.display()
            ));
        }
        let extension = permissions_extension_path()?;
        let mut builder = PiCliBuilder::new()
            .thinking(&self.thinking)
            .working_directory(&self.workdir)
            .session_id(&self.session_id)
            .tools(EDIT_TOOLS_ADDED)
            .extra_args([std::ffi::OsString::from("-e"), extension.into_os_string()]);
        // Without a chosen pair the CLI resolves its own default model.
        if let (Some(provider), Some(model)) = (self.provider.as_deref(), self.model.as_deref()) {
            builder = builder.provider(provider).model(model);
        }
        PiProcess::spawn(builder, self.permissions)
            .map_err(|err| format!("pi couldn't start: {err}"))
    }
}

/// A running `pi --mode rpc` process, read and written line by line.
struct PiProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    /// Frames that arrived while a command waited for its response.
    pending: VecDeque<Value>,
    next_id: u64,
}

impl PiProcess {
    fn spawn(builder: PiCliBuilder, permissions: Permissions) -> std::io::Result<Self> {
        let builder = builder.mode(Mode::Rpc);
        let mut command = tokio::process::Command::new("pi");
        if let Some(dir) = builder.get_working_directory() {
            command.current_dir(dir);
        }
        let mut child = command
            .args(builder.assembled_args())
            .env("MULTICODER_PERMISSIONS", permissions.as_str())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let stdin = child.stdin.take().expect("piped stdin");
        let stdout = child.stdout.take().expect("piped stdout");
        Ok(Self {
            child,
            stdin,
            // tokio splits lines on `\n` only, as the RPC framing requires.
            stdout: BufReader::new(stdout).lines(),
            pending: VecDeque::new(),
            next_id: 0,
        })
    }

    async fn write(&mut self, record: &Value) -> Result<(), String> {
        let line = format!("{record}\n");
        self.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|err| err.to_string())?;
        self.stdin.flush().await.map_err(|err| err.to_string())
    }

    async fn read(&mut self) -> Result<Option<Value>, String> {
        loop {
            let Some(line) = self
                .stdout
                .next_line()
                .await
                .map_err(|err| err.to_string())?
            else {
                return Ok(None);
            };
            let line = line.trim_end_matches('\r');
            if line.trim().is_empty() {
                continue;
            }
            return serde_json::from_str(line)
                .map(Some)
                .map_err(|err| format!("unreadable output from pi: {err}"));
        }
    }

    /// Sends `command` and waits for its response, keeping the frames that
    /// arrive in between for [`next_frame`](Self::next_frame).
    async fn request(&mut self, command: RpcCommand) -> Result<RpcResponse, String> {
        self.next_id += 1;
        let id = format!("multicoder-{}", self.next_id);
        let mut record = serde_json::to_value(&command).map_err(|err| err.to_string())?;
        record["id"] = Value::String(id.clone());
        self.write(&record).await?;
        loop {
            let Some(value) = self.read().await? else {
                return Err("the pi process exited".into());
            };
            if value.get("type").and_then(Value::as_str) == Some("response")
                && value.get("id").and_then(Value::as_str) == Some(&id)
            {
                return serde_json::from_value(value).map_err(|err| err.to_string());
            }
            self.pending.push_back(value);
        }
    }

    /// The next streamed frame, or `None` once pi exits.
    async fn next_frame(&mut self) -> Result<Option<PiFrame>, String> {
        let value = match self.pending.pop_front() {
            Some(value) => value,
            None => match self.read().await? {
                Some(value) => value,
                None => return Ok(None),
            },
        };
        PiFrame::from_value(value)
            .map(Some)
            .map_err(|err| format!("unreadable output from pi: {err}"))
    }

    async fn shutdown(mut self) {
        let _ = self.child.kill().await;
    }
}

/// Owns the session's CLI process for the conversation's lifetime. Ends —
/// and takes the process down with it — when the UI drops the conversation,
/// closing the prompt channel.
async fn run_session(mut run: PiRun, mut channels: Channels) {
    // The conversation's live pi process, kept between prompts so the
    // session's history carries over. The next prompt spawns a fresh one —
    // resuming the same persisted session — when this is `None`: after a
    // crash, a failed start, or a turn that broke.
    let mut client: Option<PiProcess> = None;
    while let Some(command) = channels.commands.recv().await {
        match command {
            Command::Prompt(prompt) => {
                answer_prompt(&mut client, &run, &prompt, &mut channels).await
            }
            Command::Permissions(permissions) => {
                if permissions != run.permissions {
                    run.permissions = permissions;
                    // The mode is fixed at spawn: stop the process so the
                    // next prompt respawns — on the same session — under
                    // the new one.
                    if let Some(client) = client.take() {
                        let _ = client.shutdown().await;
                    }
                }
            }
        }
    }
    if let Some(client) = client {
        let _ = client.shutdown().await;
    }
}

/// Answers one prompt on the conversation's live pi process when there is
/// one, and on a fresh one otherwise. A prompt the process never accepted
/// — it had died while the conversation sat idle, or refused the command —
/// is retried once on a fresh process; a turn that streamed output before
/// breaking is left failed instead, so partial answers aren't delivered
/// twice.
async fn answer_prompt(
    client: &mut Option<PiProcess>,
    run: &PiRun,
    prompt: &str,
    channels: &mut Channels,
) {
    for attempt in 0..=1 {
        let mut turn_client = match client.take() {
            Some(client) => client,
            None => match run.start_client().await {
                Ok(client) => client,
                Err(err) => {
                    let _ = channels.events.send(PiEvent::Failed(err));
                    return;
                }
            },
        };
        match run_turn(&mut turn_client, prompt, channels).await {
            Turn::Done => {
                *client = Some(turn_client);
                return;
            }
            Turn::NotAccepted(err) => {
                // The process is gone or refused the prompt; nothing
                // streamed, so drop it — its `Drop` kills the CLI — and
                // retry once on a fresh process.
                drop(turn_client);
                if attempt == 1 {
                    let _ = channels.events.send(PiEvent::Failed(err));
                    return;
                }
            }
            Turn::Broken(err) => {
                let _ = channels.events.send(PiEvent::Failed(err));
                // turn_client drops here and its `Drop` kills the CLI.
                return;
            }
        }
    }
}

/// Streams one turn's replies from the prompt ack to the CLI's `agent_end`.
///
/// Text arrives token by token as `message_update` frames carrying an
/// incremental `text_delta`, and thinking the same way through
/// `thinking_delta` — only when the run's thinking level is on and the
/// model reasons. Tool calls arrive as [`PiEvent::Tool`] where their
/// execution starts. Provider failures arrive as an assistant message
/// with stop reason `error` — reported, then the run is read to its end
/// like any other.
async fn run_turn(client: &mut PiProcess, prompt: &str, channels: &mut Channels) -> Turn {
    let ack = match client
        .request(RpcCommand::Prompt {
            id: None,
            message: prompt.to_string(),
            images: None,
            streaming_behavior: None,
        })
        .await
    {
        Ok(resp) if resp.success => resp,
        Ok(resp) => {
            return Turn::NotAccepted(format!(
                "pi couldn't accept the prompt: {}",
                resp.error.unwrap_or_else(|| resp.command.clone())
            ));
        }
        Err(err) => return Turn::NotAccepted(format!("pi couldn't accept the prompt: {err}")),
    };
    // An extension consumed the input: no run started, so there is no
    // `agent_end` to wait for.
    if ack.disposition() == Some(InputDisposition::Handled) {
        let _ = channels.events.send(PiEvent::TurnDone);
        return Turn::Done;
    }
    let _ = channels.events.send(PiEvent::TurnStart);
    loop {
        match client.next_frame().await {
            Ok(Some(PiFrame::MessageUpdate {
                assistant_message_event,
                ..
            })) => {
                let Some(event_type) = assistant_message_event.get("type").and_then(Value::as_str)
                else {
                    continue;
                };
                let Some(delta) = assistant_message_event.get("delta").and_then(Value::as_str)
                else {
                    continue;
                };
                match event_type {
                    "text_delta" => {
                        let _ = channels.events.send(PiEvent::Delta(delta.to_string()));
                    }
                    "thinking_delta" => {
                        let _ = channels.events.send(PiEvent::Thinking(delta.to_string()));
                    }
                    _ => {}
                }
            }
            Ok(Some(PiFrame::MessageEnd { message })) => {
                // Provider failures arrive as a typed assistant message
                // with stop reason "error" — fail with the provider's own
                // words; the run still closes with `agent_end`.
                if let PiMessage::Assistant {
                    stop_reason, extra, ..
                } = message.as_ref()
                    && stop_reason == "error"
                {
                    let _ = channels.events.send(PiEvent::Failed(format!(
                        "pi hit an error: {}",
                        extra
                            .get("errorMessage")
                            .and_then(|e| e.as_str())
                            .unwrap_or("(no error message)")
                    )));
                }
            }
            // Nested calls — another tool's, through `ctx.executeTool()` —
            // belong to that tool's own work and stay out of the
            // conversation's stream.
            Ok(Some(PiFrame::ToolExecutionStart {
                tool_call_id,
                tool_name,
                args,
                parent_tool_call_id: None,
            })) => {
                let _ = channels.events.send(PiEvent::Tool {
                    id: tool_call_id.clone(),
                    name: tool_name.clone(),
                    detail: permissions::describe_input(&args),
                });
            }
            Ok(Some(PiFrame::ToolExecutionEnd {
                tool_call_id,
                result,
                is_error,
                parent_tool_call_id: None,
                ..
            })) => {
                let _ = channels.events.send(PiEvent::ToolResult {
                    id: tool_call_id.clone(),
                    text: tool_result_text(&result),
                    is_error,
                });
            }
            Ok(Some(PiFrame::Unknown {
                event_type,
                payload,
            })) if event_type == "extension_ui_request" => {
                if let Err(err) = answer_ui_request(client, &payload, channels).await {
                    return Turn::Broken(format!("pi stopped answering: {err}"));
                }
            }
            Ok(Some(PiFrame::AgentEnd { .. })) => {
                let _ = channels.events.send(PiEvent::TurnDone);
                return Turn::Done;
            }
            Ok(Some(_)) => {}
            Ok(None) => return Turn::Broken("The pi session ended.".into()),
            Err(err) => {
                return Turn::Broken(format!("pi stopped answering: {err}"));
            }
        }
    }
}

/// A tool result as text: the model-facing content blocks' text when the
/// result carries them, a bare string as it is, and anything else as JSON.
fn tool_result_text(result: &Value) -> String {
    match result {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => {
            if let Some(parts) = other.get("content").and_then(Value::as_array) {
                let text: Vec<&str> = parts
                    .iter()
                    .filter_map(|part| part.get("text").and_then(Value::as_str))
                    .collect();
                if !text.is_empty() {
                    return text.join("\n");
                }
            }
            other.to_string()
        }
    }
}

/// Answers one extension dialog. A `confirm` — the permission extension's,
/// or any other extension's — goes to the user as an approval, and a
/// `select` or `input` as a question; the other dialogs have no UI here and
/// are cancelled so the extension doesn't hang.
async fn answer_ui_request(
    client: &mut PiProcess,
    request: &Value,
    channels: &mut Channels,
) -> Result<(), String> {
    let Some(id) = request.get("id").and_then(Value::as_str) else {
        return Ok(());
    };
    let text = |key: &str| request.get(key).and_then(Value::as_str).unwrap_or_default();
    let response = match text("method") {
        "confirm" => {
            let approval = ApprovalRequest {
                id: id.to_string(),
                title: text("title").to_string(),
                detail: permissions::truncate(text("message")),
            };
            let _ = channels.events.send(PiEvent::Approval(approval));
            let allow = matches!(
                await_answer(&mut channels.answers, id).await,
                Reply::Decision(true)
            );
            json!({"type": "extension_ui_response", "id": id, "confirmed": allow})
        }
        "select" | "input" => {
            let _ = channels
                .events
                .send(PiEvent::Question(question_from_dialog(id, request)));
            // The CLI holds the tool call until this answer; the agent
            // waits on the dialog like it waits on an approval.
            match await_answer(&mut channels.answers, id).await {
                Reply::Answered(answers) => json!({
                    "type": "extension_ui_response",
                    "id": id,
                    "value": answers.into_iter().next().unwrap_or_default(),
                }),
                _ => json!({"type": "extension_ui_response", "id": id, "cancelled": true}),
            }
        }
        "editor" => json!({"type": "extension_ui_response", "id": id, "cancelled": true}),
        // Notifications and status updates expect no answer.
        _ => return Ok(()),
    };
    client.write(&response).await
}

/// One extension dialog as a [`QuestionRequest`]: a `select` carries the
/// options the extension offers, an `input` takes a free-form answer.
fn question_from_dialog(id: &str, request: &Value) -> QuestionRequest {
    let options = request
        .get("options")
        .and_then(Value::as_array)
        .map(|options| {
            options
                .iter()
                .filter_map(Value::as_str)
                .map(|label| QuestionOption {
                    label: label.to_string(),
                    description: None,
                })
                .collect()
        })
        .unwrap_or_default();
    QuestionRequest {
        id: id.to_string(),
        questions: vec![Question {
            question: request
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            header: String::new(),
            options,
            multi_select: false,
        }],
    }
}

/// Waits for the user's answer to approval or question `id`. Answers to
/// requests that are no longer pending are dropped; a closed channel — the
/// conversation went away — reads as a skip, which denies or cancels.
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
    use uuid::Uuid;

    /// Drives one prompt to its end on the session runtime and returns the
    /// streamed text, whether the turn completed, and any failure — a
    /// catalog walk tries the next model when a turn fails.
    fn answer_one_turn(
        session: &PiSession,
        events: &mut mpsc::UnboundedReceiver<PiEvent>,
        prompt: &str,
    ) -> (String, bool, Option<String>) {
        let (text, done, failed, _) = answer_one_turn_deciding(session, events, prompt, false);
        (text, done, failed)
    }

    /// Like [`answer_one_turn`], answering every approval with `allow` and
    /// also returning the approvals the turn asked for.
    fn answer_one_turn_deciding(
        session: &PiSession,
        events: &mut mpsc::UnboundedReceiver<PiEvent>,
        prompt: &str,
        allow: bool,
    ) -> (String, bool, Option<String>, Vec<ApprovalRequest>) {
        session.send(prompt);
        runtime().block_on(async {
            let mut text = String::new();
            let mut done = false;
            let mut failed = None;
            let mut approvals = Vec::new();
            while let Some(event) = events.recv().await {
                match event {
                    PiEvent::Delta(delta) => text.push_str(&delta),
                    PiEvent::TurnDone => {
                        done = true;
                        break;
                    }
                    PiEvent::Failed(err) => {
                        failed = Some(err);
                        break;
                    }
                    PiEvent::TurnStart
                    | PiEvent::Thinking(_)
                    | PiEvent::Tool { .. }
                    | PiEvent::ToolResult { .. } => {}
                    PiEvent::Approval(request) => {
                        session.answer(&request.id, allow);
                        approvals.push(request);
                    }
                    PiEvent::Question(request) => session.skip_question(&request.id),
                }
            }
            (text, done, failed, approvals)
        })
    }

    /// Live test: a supervised session asks before running a command, and a
    /// denial keeps the command from running; under allow-edits a file write
    /// goes through unasked. Walks the catalog like the smoke test, since
    /// which model works depends on the machine. Run with:
    ///   cargo test -- --ignored
    #[test]
    #[ignore]
    fn approvals_follow_the_permission_mode() {
        let dir = std::env::temp_dir().join(format!(
            "multicoder-pi-approval-test-{}",
            std::process::id()
        ));
        let models = runtime()
            .block_on(list_models().recv())
            .expect("the model list closed without a result")
            .expect("list_models failed");

        let mut problems = Vec::new();
        for model in models.iter().take(8) {
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let start = |permissions| {
                PiSession::start(
                    &dir,
                    Some(&model.provider),
                    Some(&model.id),
                    "off",
                    &Uuid::new_v4().to_string(),
                    permissions,
                )
            };

            let (session, mut events) = start(Permissions::Supervised);
            let (_, done, failed, approvals) = answer_one_turn_deciding(
                &session,
                &mut events,
                "Use the bash tool to run exactly: touch denied.txt",
                false,
            );
            drop(session);
            if !done
                || !approvals
                    .iter()
                    .any(|a| a.detail.contains("touch denied.txt"))
            {
                problems.push(format!("{}: no approval asked ({failed:?})", model.id));
                continue;
            }
            assert!(!dir.join("denied.txt").exists(), "a denied command ran");

            let (session, mut events) = start(Permissions::AllowEdits);
            let (_, done, failed, approvals) = answer_one_turn_deciding(
                &session,
                &mut events,
                "Use the write tool to create notes.txt containing the word hello.",
                false,
            );
            drop(session);
            if !done || !dir.join("notes.txt").exists() {
                problems.push(format!("{}: the edit didn't run ({failed:?})", model.id));
                continue;
            }
            assert!(approvals.is_empty(), "an edit asked first: {approvals:?}");
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let _ = std::fs::remove_dir_all(&dir);
        panic!(
            "no catalog model completed the check:\n{}",
            problems.join("\n")
        );
    }

    /// Live smoke test: drives one real turn against the installed pi CLI
    /// (needs `pi` on PATH — Node 22+ — and the omlx provider's server up).
    /// Run with:
    ///   cargo test -- --ignored
    #[test]
    #[ignore]
    fn session_answers_a_prompt() {
        let dir = std::env::temp_dir().join(format!("multicoder-pi-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Nothing is pinned in code, so the test walks the catalog until a
        // model answers: which one works depends on the machine's providers
        // and account.
        let models = runtime()
            .block_on(list_models().recv())
            .expect("the model list closed without a result")
            .expect("list_models failed");
        assert!(!models.is_empty(), "the catalog lists no models");

        let mut problems = Vec::new();
        for model in models.iter().take(8) {
            let (session, mut events) = PiSession::start(
                &dir,
                Some(&model.provider),
                Some(&model.id),
                "off",
                &Uuid::new_v4().to_string(),
                Permissions::Supervised,
            );
            let (text, done, failed) =
                answer_one_turn(&session, &mut events, "Reply with exactly one word: pong");
            // Dropping the session closes the prompt channel; the task takes
            // the CLI down with it.
            drop(session);

            if done && text.to_lowercase().contains("pong") {
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            problems.push(match failed {
                Some(err) => format!("{}: {err}", model.id),
                None => format!("{}: no pong in the reply: {text:?}", model.id),
            });
        }
        let _ = std::fs::remove_dir_all(&dir);
        panic!(
            "no catalog model answered a prompt:\n{}",
            problems.join("\n")
        );
    }

    /// Live test: the agent calls the extension's `ask_user` tool, and its
    /// dialog reaches the conversation as a question carrying the options
    /// the agent offered; the answer goes back as the tool's result, and the
    /// agent names it in its reply. Walks the catalog like
    /// [`session_answers_a_prompt`]. Run with:
    ///   cargo test -- --ignored
    #[test]
    #[ignore]
    fn session_answers_a_question() {
        let dir = std::env::temp_dir().join(format!(
            "multicoder-pi-question-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let models = runtime()
            .block_on(list_models().recv())
            .expect("the model list closed without a result")
            .expect("list_models failed");
        assert!(!models.is_empty(), "the catalog lists no models");

        let prompt = "Use the ask_user tool exactly once, asking exactly the question \
                      'Which fruit do you prefer?' with exactly these options: Apple, Banana. \
                      After I answer, reply with exactly one sentence naming the fruit I picked.";
        let mut problems = Vec::new();
        for model in models.iter().take(8) {
            let (session, mut events) = PiSession::start(
                &dir,
                Some(&model.provider),
                Some(&model.id),
                "off",
                &Uuid::new_v4().to_string(),
                Permissions::Supervised,
            );
            session.send(prompt);
            let (text, done, failed, question) = runtime().block_on(async {
                let mut text = String::new();
                let mut done = false;
                let mut failed = None;
                let mut question = None;
                while let Some(event) = events.recv().await {
                    match event {
                        PiEvent::Delta(delta) => text.push_str(&delta),
                        PiEvent::TurnDone => {
                            done = true;
                            break;
                        }
                        PiEvent::Failed(err) => {
                            failed = Some(err);
                            break;
                        }
                        PiEvent::Question(request) => {
                            session.answer_question(&request.id, vec!["Banana".to_string()]);
                            question = Some(request);
                        }
                        _ => {}
                    }
                }
                (text, done, failed, question)
            });
            drop(session);

            if done
                && text.to_lowercase().contains("banana")
                && let Some(question) = question
            {
                assert_eq!(question.questions.len(), 1);
                let asked = &question.questions[0];
                assert!(
                    asked.question.to_lowercase().contains("fruit"),
                    "the question lost its text: {asked:?}"
                );
                let labels: Vec<&str> = asked.options.iter().map(|o| o.label.as_str()).collect();
                assert_eq!(labels, ["Apple", "Banana"]);
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            problems.push(match failed {
                Some(err) => format!("{}: {err}", model.id),
                None => format!(
                    "{}: the question never came back answered: {text:?}",
                    model.id
                ),
            });
        }
        let _ = std::fs::remove_dir_all(&dir);
        panic!(
            "no catalog model answered a question:\n{}",
            problems.join("\n")
        );
    }

    /// Live smoke test: a reasoning model at a thinking level streams its
    /// thinking text alongside its reply — the [`PiEvent::Thinking`]s the
    /// conversation renders live (needs `pi` on PATH and a working
    /// provider). Models that don't reason get no thinking, so the test
    /// walks the reasoning models until one answers; a machine whose
    /// catalog holds none skips the check. Run with:
    ///   cargo test -- --ignored
    #[test]
    #[ignore]
    fn reasoning_models_stream_their_thinking() {
        let dir = std::env::temp_dir().join(format!(
            "multicoder-pi-thinking-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let models = runtime()
            .block_on(list_models().recv())
            .expect("the model list closed without a result")
            .expect("list_models failed");
        let reasoning: Vec<&PiModel> = models
            .iter()
            .filter(|model| model.reasoning)
            .take(4)
            .collect();
        if reasoning.is_empty() {
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }

        let mut problems = Vec::new();
        for model in reasoning {
            let (session, mut events) = PiSession::start(
                &dir,
                Some(&model.provider),
                Some(&model.id),
                "high",
                &Uuid::new_v4().to_string(),
                Permissions::Supervised,
            );
            session.send("What is 17 * 23? Think it through step by step.");
            let (thinking, done, failed) = runtime().block_on(async {
                let mut thinking = String::new();
                let mut done = false;
                let mut failed = None;
                while let Some(event) = events.recv().await {
                    match event {
                        PiEvent::Thinking(delta) => thinking.push_str(&delta),
                        PiEvent::TurnDone => {
                            done = true;
                            break;
                        }
                        PiEvent::Failed(err) => {
                            failed = Some(err);
                            break;
                        }
                        // The prompt needs no tool, but a call that
                        // arrives anyway must not hang the test.
                        PiEvent::Approval(request) => session.answer(&request.id, false),
                        PiEvent::Question(request) => session.skip_question(&request.id),
                        _ => {}
                    }
                }
                (thinking, done, failed)
            });
            // Dropping the session closes the prompt channel; the task
            // takes the CLI down with it.
            drop(session);

            if !done {
                problems.push(format!(
                    "{}: the turn never completed ({failed:?})",
                    model.id
                ));
                continue;
            }
            if thinking.is_empty() {
                problems.push(format!("{}: the turn streamed no thinking", model.id));
                continue;
            }
            let _ = std::fs::remove_dir_all(&dir);
            return;
        }
        let _ = std::fs::remove_dir_all(&dir);
        panic!(
            "no reasoning model streamed its thinking:\n{}",
            problems.join("\n")
        );
    }

    /// Live smoke test: a conversation continues after an app restart —
    /// restarting the session under the same id resumes the transcript pi
    /// persisted for it, so the agent remembers turns from before the
    /// restart. Run with:
    ///   cargo test -- --ignored
    #[test]
    #[ignore]
    fn session_resumes_after_restart() {
        let dir =
            std::env::temp_dir().join(format!("multicoder-pi-resume-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let models = runtime()
            .block_on(list_models().recv())
            .expect("the model list closed without a result")
            .expect("list_models failed");
        assert!(!models.is_empty(), "the catalog lists no models");

        let mut problems = Vec::new();
        for model in models.iter().take(8) {
            let session_id = Uuid::new_v4().to_string();
            // The "first app run": teach the session a word.
            let (session, mut events) = PiSession::start(
                &dir,
                Some(&model.provider),
                Some(&model.id),
                "off",
                &session_id,
                Permissions::Supervised,
            );
            let (_first, done, failed) = answer_one_turn(
                &session,
                &mut events,
                "Remember this secret word: durian. Reply with exactly: OK",
            );
            // Dropping the session takes the CLI down, like an app restart.
            drop(session);
            if !done {
                problems.push(match failed {
                    Some(err) => format!("{}: {err}", model.id),
                    None => format!("{}: the first turn never completed", model.id),
                });
                continue;
            }

            // The "second app run": resume the same id and ask for recall —
            // only pi's persisted history can answer this.
            let (session, mut events) = PiSession::start(
                &dir,
                Some(&model.provider),
                Some(&model.id),
                "off",
                &session_id,
                Permissions::Supervised,
            );
            let (resumed, done, failed) = answer_one_turn(
                &session,
                &mut events,
                "What was the secret word I told you earlier? Reply with just that word.",
            );
            drop(session);

            if done && resumed.to_lowercase().contains("durian") {
                let _ = std::fs::remove_dir_all(&dir);
                return;
            }
            problems.push(match failed {
                Some(err) => format!("{}: {err}", model.id),
                None => format!(
                    "{}: the resumed session forgot the word: {resumed:?}",
                    model.id
                ),
            });
        }
        let _ = std::fs::remove_dir_all(&dir);
        panic!(
            "no catalog model resumed and recalled:\n{}",
            problems.join("\n")
        );
    }

    /// Live smoke test: lists pi's available models against the installed pi
    /// CLI (needs `pi` on PATH). Run with:
    ///   cargo test -- --ignored
    #[test]
    #[ignore]
    fn lists_available_models() {
        let mut results = list_models();
        let models = runtime()
            .block_on(results.recv())
            .expect("the model list closed without a result")
            .expect("list_models failed");
        assert!(!models.is_empty(), "the catalog lists no models");
    }
}

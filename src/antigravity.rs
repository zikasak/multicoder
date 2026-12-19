//! Wires the Antigravity CLI into the app: one long-lived `agy acp`
//! session per conversation, driven on a dedicated tokio runtime thread
//! and streamed back to the UI over channels.
//!
//! `agy acp` speaks the Agent Client Protocol (ACP) over stdio — the same
//! JSON-RPC protocol editors drive Antigravity with — so this backend is a
//! small ACP client rather than another CLI-protocol binding:
//! `initialize`, then `session/new` (or `session/load` to resume a stored
//! session), then one `session/prompt` per turn. The agent streams the
//! turn back as `session/update` notifications — reply text in
//! `agent_message_chunk`, tool calls in `tool_call` — and closes each turn
//! with the prompt's response.
//!
//! Mirrors [`crate::pi`]: the runtime's worker thread owns the session
//! task, which drives the process without any `block_on` from the app and
//! pushes [`AntigravityEvent`]s through an unbounded channel; the UI task
//! awaits them with `recv().await`. The session keeps its `agy` process
//! alive between prompts, and Antigravity persists the session on disk
//! under its id: a start after an app restart — or after the process died —
//! loads that id, so the agent picks up with the history it already has.
//! Antigravity assigns the session id itself, so a start reports it back
//! through [`AntigravityEvent::Session`] for the conversation to store; a
//! stored id the agent no longer knows falls back to a fresh session.
//!
//! Approvals: ACP gives the client the ask — the agent raises
//! `session/request_permission` for a tool call its mode doesn't settle,
//! and the app answers it with the user's verdict. The conversation's mode
//! maps onto the agent's own execution modes, set at every start:
//! Supervised runs the agent in `default` mode (edits and commands ask),
//! Allow edits in `accept-edits` (workspace edits settle themselves, the
//! rest ask), and Full access starts the process with
//! `--dangerously-skip-permissions` so nothing asks. A mode change stops
//! the process and the next prompt respawns it — resuming the same
//! session — under the new one, like the other backends.
//!
//! Two caveats: the agent's own global permission rules (the user's `agy`
//! settings) can settle a call before it ever reaches the app, and the
//! agent never streams its thinking text, so an Antigravity conversation
//! shows no thinking blocks however high its thinking level is.

use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{mpsc, oneshot};

use crate::permissions::{self, ApprovalRequest, Permissions};

/// A model Antigravity can run, as its session reports it.
#[derive(Debug, Clone, PartialEq)]
pub struct AntigravityModel {
    /// The model's slug, passed to `session/set_model`.
    pub id: String,
    /// The model's display name.
    pub name: String,
}

/// Lists the models Antigravity can run. Spawns a transient `agy acp`
/// session just to ask — the catalog rides on `session/new` — then shuts
/// it down; the conversation sessions never see it. The probe runs on the
/// session runtime, so this returns a receiver the UI awaits rather than
/// running the work inline.
pub fn list_models() -> mpsc::UnboundedReceiver<Result<Vec<AntigravityModel>, String>> {
    let (results_tx, results_rx) = mpsc::unbounded_channel();
    runtime().spawn(async move {
        let _ = results_tx.send(fetch_models().await);
    });
    results_rx
}

/// Asks a transient `agy acp` session for its model catalog.
async fn fetch_models() -> Result<Vec<AntigravityModel>, String> {
    let workdir = probe_dir();
    let mut proc = AgYProcess::spawn(&workdir, Permissions::Supervised)
        .map_err(|err| format!("Antigravity couldn't start: {err}"))?;
    initialize(&mut proc).await?;
    let result = proc
        .request("session/new", session_params(&workdir, None))
        .await?;
    let models = result
        .get("models")
        .and_then(|models| models.get("availableModels"))
        .and_then(Value::as_array)
        .map(|models| {
            models
                .iter()
                .filter_map(|model| {
                    Some(AntigravityModel {
                        id: model.get("modelId")?.as_str()?.to_string(),
                        name: model.get("name")?.as_str()?.to_string(),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    proc.shutdown().await;
    Ok(models)
}

/// An empty working directory for the catalog probe. Running the agent in
/// `~` made CLIs scan privacy-protected folders and trigger macOS TCC
/// prompts.
fn probe_dir() -> PathBuf {
    std::env::home_dir()
        .map(|home| home.join(".multicoder").join("agy-probe"))
        .filter(|dir| std::fs::create_dir_all(dir).is_ok())
        .unwrap_or_else(std::env::temp_dir)
}

/// What a conversation's Antigravity session streams back to the UI.
#[derive(Debug)]
pub enum AntigravityEvent {
    /// The session began answering a prompt; any previous turn's text is
    /// now final.
    TurnStart,
    /// Incremental assistant text for the turn in progress.
    Delta(String),
    /// The agent invoked a tool: its id, its name, and a summary of the
    /// call's input. Tool calls arrive where they happen in the turn, so
    /// blocks of any kind keep the order the agent produced them in.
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
    /// The session id the agent assigned, for the conversation to store
    /// and a later start to resume under.
    Session(String),
    /// A tool call waits for the user; answer with
    /// [`AntigravitySession::answer`].
    Approval(ApprovalRequest),
    /// The agent finished the turn with the prompt's response.
    TurnDone,
    /// The session could not carry the turn; the UI shows this as an error.
    Failed(String),
}

/// A conversation's handle onto its Antigravity session. Cheap to clone:
/// the payload is a channel sender.
#[derive(Clone)]
pub struct AntigravitySession {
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

impl AntigravitySession {
    /// Starts a session whose agent works in `workdir`, on the given model
    /// slug and thinking level; `None` leaves the agent's default model in
    /// place. The CLI process spawns lazily, on the first prompt. Returns
    /// the handle plus the event stream for the UI to listen on.
    ///
    /// `session_id` is the Antigravity session the conversation resumes:
    /// with one, the start loads it — restoring the transcript the agent
    /// persisted for it — and falls back to a fresh session when the agent
    /// no longer knows the id; without one, a fresh session begins and its
    /// id comes back through [`AntigravityEvent::Session`].
    ///
    /// `permissions` is the conversation's mode; see the module docs for
    /// how it maps onto the agent's execution modes.
    pub fn start(
        workdir: &Path,
        model: Option<&str>,
        thinking: &str,
        session_id: Option<&str>,
        permissions: Permissions,
    ) -> (Self, mpsc::UnboundedReceiver<AntigravityEvent>) {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (prompts_tx, prompts_rx) = mpsc::unbounded_channel();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (answers_tx, answers_rx) = mpsc::unbounded_channel();
        let (stop_tx, stop_rx) = oneshot::channel();
        let run = AgYRun {
            workdir: workdir.to_path_buf(),
            model: model.map(str::to_string),
            thinking: thinking.to_string(),
            session_id: session_id.map(str::to_string),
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

    /// Changes the conversation's permission mode. The mode is fixed at
    /// spawn — Full access's skip flag is a process flag — so a change
    /// stops the running process once the turn in progress ends; the next
    /// prompt respawns it on the same session, so the history carries over
    /// under the new mode.
    pub fn set_permissions(&self, permissions: Permissions) {
        let _ = self.commands.send(Command::Permissions(permissions));
    }

    /// Allows or denies the tool call behind an
    /// [`AntigravityEvent::Approval`].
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
    events: mpsc::UnboundedSender<AntigravityEvent>,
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
            .expect("could not start the Antigravity session runtime")
    })
}

/// How a turn ended, and what that means for the session's process.
enum Turn {
    /// The turn ran to the agent's response; the process is still usable.
    Done,
    /// The prompt was never accepted — the process had died, refused the
    /// command, or the session was rejected — and nothing streamed, so the
    /// caller may retry on a fresh process. Carries the failure for the UI
    /// if the retry fails too.
    NotAccepted(String),
    /// The turn broke mid-stream after output was already emitted; the
    /// process is gone. Carries the failure for the UI.
    Broken(String),
}

/// What an Antigravity session runs as: the folder its agent works in, the
/// model that drives it, the session id it resumes, and what its agent may
/// do unasked.
struct AgYRun {
    workdir: PathBuf,
    model: Option<String>,
    thinking: String,
    session_id: Option<String>,
    permissions: Permissions,
}

/// The execution mode an Antigravity session runs in for the
/// conversation's permission mode. Full access adds the process's
/// skip-permissions flag instead — see [`AgYProcess::spawn`].
fn execution_mode(permissions: Permissions) -> &'static str {
    match permissions {
        Permissions::Supervised => "default",
        Permissions::AllowEdits => "accept-edits",
        Permissions::FullAccess => "default",
    }
}

/// A running `agy acp` process, read and written line by line.
struct AgYProcess {
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    /// Frames that arrived while a request waited for its response.
    pending: VecDeque<Value>,
    next_id: u64,
    /// The session the process runs, set once `session/new` or
    /// `session/load` has answered.
    session_id: String,
}

impl AgYProcess {
    /// Spawns `agy acp` for a run in `workdir`. Full access rides the
    /// process's `--dangerously-skip-permissions` flag, which no session
    /// method can toggle, so it is the one mode fixed at spawn.
    fn spawn(workdir: &Path, permissions: Permissions) -> std::io::Result<Self> {
        let mut command = tokio::process::Command::new("agy");
        command.current_dir(workdir);
        command.arg("acp");
        if permissions == Permissions::FullAccess {
            command.arg("--dangerously-skip-permissions");
        }
        let mut child = command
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
            // tokio splits lines on `\n` only, as the JSON-RPC framing
            // requires.
            stdout: BufReader::new(stdout).lines(),
            pending: VecDeque::new(),
            next_id: 0,
            session_id: String::new(),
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

    /// The next frame, held ones first, or `None` once the process exits.
    async fn next(&mut self) -> Result<Option<Value>, String> {
        if let Some(value) = self.pending.pop_front() {
            return Ok(Some(value));
        }
        self.read().await
    }

    /// The next frame straight from the process, held ones ignored.
    ///
    /// [`request`](Self::request) reads through here rather than [`next`](Self::next):
    /// a frame held for the turn loop must not come back around, or a
    /// notification that arrived mid-request would be re-served forever
    /// and the response behind it never read.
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
                .map_err(|err| format!("unreadable output from Antigravity: {err}"));
        }
    }

    /// Writes a request and returns its id, without waiting for the
    /// response; the turn loop reads it among the frames.
    async fn send_request(&mut self, method: &str, params: Value) -> Result<u64, String> {
        self.next_id += 1;
        let id = self.next_id;
        self.write(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}))
            .await?;
        Ok(id)
    }

    /// Sends `method` and waits for its response, keeping the frames that
    /// arrive in between for [`next`](Self::next).
    async fn request(&mut self, method: &str, params: Value) -> Result<Value, String> {
        let id = self.send_request(method, params).await?;
        loop {
            let Some(value) = self.read().await? else {
                return Err("the Antigravity process exited".into());
            };
            if value.get("method").is_none() && value.get("id").and_then(Value::as_u64) == Some(id)
            {
                if let Some(error) = value.get("error") {
                    return Err(error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("the request failed")
                        .to_string());
                }
                return Ok(value.get("result").cloned().unwrap_or(Value::Null));
            }
            self.pending.push_back(value);
        }
    }

    /// Answers one of the agent's requests — a `session/request_permission`
    /// ask, or anything else, which the agent is told it can't have.
    async fn respond(&mut self, id: Value, result: Value) -> Result<(), String> {
        self.write(&json!({"jsonrpc": "2.0", "id": id, "result": result}))
            .await
    }

    /// Discards the history replay a `session/load` emits.
    ///
    /// After a load the agent replays the conversation's stored turns as
    /// `session/update` notifications. The app renders history from its own
    /// store, so the replay is redundant — and leaking it into the next
    /// turn would duplicate the conversation at its top. Drains until the
    /// stream goes quiet, bounded so a slow replay can't stall the first
    /// prompt forever; a non-update frame is kept for the turn loop.
    async fn drain_replay(&mut self) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let frame = match tokio::time::timeout(Duration::from_millis(400), self.next()).await {
                Err(_) => return,
                Ok(Ok(frame)) => frame,
                Ok(Err(_)) => return,
            };
            let Some(frame) = frame else { return };
            if frame.get("method").and_then(Value::as_str) != Some("session/update") {
                self.pending.push_back(frame);
                return;
            }
            if tokio::time::Instant::now() >= deadline {
                return;
            }
        }
    }

    async fn shutdown(mut self) {
        let _ = self.child.kill().await;
    }
}

/// The `session/load` params resuming `session_id`, or the `session/new`
/// params beginning a fresh session.
fn session_params(workdir: &Path, session_id: Option<&str>) -> Value {
    match session_id {
        Some(id) => json!({"cwd": workdir, "sessionId": id}),
        None => json!({"cwd": workdir, "mcpServers": []}),
    }
}

/// Owns the session's CLI process for the conversation's lifetime. Ends —
/// and takes the process down with it — when the UI drops the conversation,
/// closing the prompt channel.
async fn run_session(mut run: AgYRun, mut channels: Channels) {
    // The conversation's live agy process, kept between prompts so the
    // session's history carries over. The next prompt spawns a fresh one —
    // resuming the same session — when this is `None`: after a crash, a
    // failed start, or a turn that broke.
    let mut client: Option<AgYProcess> = None;
    while let Some(command) = channels.commands.recv().await {
        match command {
            Command::Prompt(prompt) => {
                answer_prompt(&mut client, &mut run, &prompt, &mut channels).await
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

/// Answers one prompt on the conversation's live process when there is
/// one, and on a fresh one otherwise. A prompt the process never accepted
/// — it had died while the conversation sat idle, or refused the command —
/// is retried once on a fresh process; a turn that streamed output before
/// breaking is left failed instead, so partial answers aren't delivered
/// twice.
async fn answer_prompt(
    client: &mut Option<AgYProcess>,
    run: &mut AgYRun,
    prompt: &str,
    channels: &mut Channels,
) {
    for attempt in 0..=1 {
        let mut proc = match client.take() {
            Some(proc) => proc,
            None => match start_client(run).await {
                Ok(proc) => {
                    // A retry after a start that created a session resumes
                    // that session, not another fresh one.
                    run.session_id = Some(proc.session_id.clone());
                    proc
                }
                Err(err) => {
                    let _ = channels.events.send(AntigravityEvent::Failed(err));
                    return;
                }
            },
        };
        // The agent's session id — new on a fresh start, the resumed one
        // otherwise — for the conversation to store.
        let _ = channels
            .events
            .send(AntigravityEvent::Session(proc.session_id.clone()));
        match run_turn(&mut proc, prompt, channels).await {
            Turn::Done => {
                *client = Some(proc);
                return;
            }
            Turn::NotAccepted(err) => {
                // The process is gone or refused the prompt; nothing
                // streamed, so drop it — its `Drop` kills the CLI — and
                // retry once on a fresh process.
                drop(proc);
                if attempt == 1 {
                    let _ = channels.events.send(AntigravityEvent::Failed(err));
                    return;
                }
            }
            Turn::Broken(err) => {
                let _ = channels.events.send(AntigravityEvent::Failed(err));
                // proc drops here and its `Drop` kills the CLI.
                return;
            }
        }
    }
}

/// Spawns `agy acp` and brings it to a ready session: the handshake, then
/// the conversation's session — loaded under the stored id when there is
/// one, fresh otherwise — with the conversation's mode, model and thinking
/// level applied.
async fn start_client(run: &AgYRun) -> Result<AgYProcess, String> {
    if !run.workdir.exists() {
        return Err(format!(
            "Antigravity couldn't start: the folder {} doesn't exist.",
            run.workdir.display()
        ));
    }
    let mut proc = AgYProcess::spawn(&run.workdir, run.permissions)
        .map_err(|err| format!("Antigravity couldn't start: {err}"))?;
    initialize(&mut proc).await?;

    // A stored session is resumed; one the agent no longer knows — a
    // deleted conversation, or an id from before the agent's store was
    // cleared — falls back to a fresh session rather than failing the
    // conversation.
    let (result, loaded_id) = match run.session_id.as_deref() {
        Some(id) => match proc
            .request("session/load", session_params(&run.workdir, Some(id)))
            .await
        {
            // The ACP v1 load response carries no session id — the session
            // is the one this request named — so keep the requested id.
            Ok(result) => (result, Some(id.to_string())),
            Err(_) => (
                proc.request("session/new", session_params(&run.workdir, None))
                    .await?,
                None,
            ),
        },
        None => (
            proc.request("session/new", session_params(&run.workdir, None))
                .await?,
            None,
        ),
    };
    // A fresh session takes the id the agent assigns in its response; a
    // load keeps the requested id and replays the stored history.
    let loaded = loaded_id.is_some();
    let session_id = match loaded_id {
        Some(id) => id,
        None => result
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    };
    proc.session_id = session_id;
    if loaded {
        proc.drain_replay().await;
    }

    let session_id = proc.session_id.to_string();
    proc.request(
        "session/set_mode",
        json!({"sessionId": session_id, "modeId": execution_mode(run.permissions)}),
    )
    .await?;
    if let Some(model) = run.model.as_deref() {
        proc.request(
            "session/set_model",
            json!({"sessionId": session_id, "modelId": model}),
        )
        .await?;
    }
    // A thinking level the chosen model doesn't offer is skipped rather
    // than failing the turn: the session keeps its own default.
    let _ = proc
        .request(
            "session/set_config_option",
            json!({
                "sessionId": session_id,
                "configId": "thought_level",
                "value": run.thinking,
            }),
        )
        .await;
    Ok(proc)
}

/// The ACP handshake: the protocol version and the client's capabilities.
/// The client asks for no file-system or terminal access, so the agent
/// never raises those requests — the only one it can raise is a tool
/// permission ask.
async fn initialize(proc: &mut AgYProcess) -> Result<(), String> {
    proc.request(
        "initialize",
        json!({
            "protocolVersion": 1,
            "clientCapabilities": {"fs": {"readTextFile": false, "writeTextFile": false}},
        }),
    )
    .await
    .map(|_| ())
}

/// Streams one turn's replies from the prompt write to the agent's
/// response.
///
/// Reply text arrives as `agent_message_chunk` updates and tool calls as
/// `tool_call` updates, each where it happens in the turn, so blocks of any
/// kind keep the order the agent produced them in. A tool call the agent's
/// mode doesn't settle arrives as a `session/request_permission` request,
/// which goes to the user as an [`AntigravityEvent::Approval`] and is
/// answered with their verdict.
async fn run_turn(proc: &mut AgYProcess, prompt: &str, channels: &mut Channels) -> Turn {
    let prompt_id = match proc
        .send_request(
            "session/prompt",
            json!({"sessionId": proc.session_id, "prompt": [{"type": "text", "text": prompt}]}),
        )
        .await
    {
        Ok(id) => id,
        Err(err) => {
            return Turn::NotAccepted(format!("Antigravity couldn't accept the prompt: {err}"));
        }
    };
    let _ = channels.events.send(AntigravityEvent::TurnStart);
    let mut produced = false;
    let mut seen_tools = HashSet::new();
    loop {
        let value = match proc.next().await {
            Ok(Some(value)) => value,
            // The process ended. Nothing streamed yet means the prompt was
            // never answered — a retry on a fresh process is safe; output
            // already out means the turn broke half-delivered.
            Ok(None) => {
                return if produced {
                    Turn::Broken("The Antigravity session ended.".into())
                } else {
                    Turn::NotAccepted("The Antigravity session ended.".into())
                };
            }
            Err(err) => {
                return if produced {
                    Turn::Broken(format!("Antigravity stopped answering: {err}"))
                } else {
                    Turn::NotAccepted(format!("Antigravity stopped answering: {err}"))
                };
            }
        };
        // The prompt's response closes the turn; an error on it failed the
        // prompt before anything streamed.
        if value.get("method").is_none()
            && value.get("id").and_then(Value::as_u64) == Some(prompt_id)
        {
            if let Some(error) = value.get("error") {
                let message = error
                    .get("message")
                    .and_then(Value::as_str)
                    .unwrap_or("the turn failed");
                return if produced {
                    Turn::Broken(format!("Antigravity hit an error: {message}"))
                } else {
                    Turn::NotAccepted(format!("Antigravity couldn't answer: {message}"))
                };
            }
            let _ = channels.events.send(AntigravityEvent::TurnDone);
            return Turn::Done;
        }
        match value.get("method").and_then(Value::as_str) {
            Some("session/request_permission") => {
                if let Err(err) = answer_permission(proc, &value, channels).await {
                    return Turn::Broken(format!("Antigravity stopped answering: {err}"));
                }
            }
            // Anything else the agent asks for — a file read, a terminal —
            // the client didn't offer, so it is refused rather than left
            // hanging.
            Some(method) if value.get("id").is_some() => {
                let _ = proc
                    .respond(
                        value.get("id").cloned().unwrap_or(Value::Null),
                        json!({"error": {"code": -32601, "message": format!("{method} is not supported by this client")}}),
                    )
                    .await;
            }
            Some("session/update") => {
                if let Some(event) = turn_update(&value, &mut seen_tools) {
                    produced = true;
                    let _ = channels.events.send(event);
                }
            }
            // Notifications and responses to finished requests carry no
            // turn content.
            _ => {}
        }
    }
}

/// Folds one `session/update` frame into the turn's stream: reply text and
/// the first sight of a tool call, in the order the agent produced them.
/// Everything else — plan updates, usage, the session's own config
/// notices — carries no conversation content.
fn turn_update(value: &Value, seen_tools: &mut HashSet<String>) -> Option<AntigravityEvent> {
    let update = value
        .get("params")
        .and_then(|params| params.get("update"))?;
    match update.get("sessionUpdate").and_then(Value::as_str)? {
        "agent_message_chunk" => {
            let text = update
                .get("content")
                .and_then(|content| content.get("text"))
                .and_then(Value::as_str)?;
            Some(AntigravityEvent::Delta(text.to_string()))
        }
        "tool_call" => {
            // A subagent's calls belong to that tool's own work and stay
            // out of the conversation's stream.
            if update.get("parentToolCallId").is_some() {
                return None;
            }
            let id = update.get("toolCallId").and_then(Value::as_str)?;
            if !seen_tools.insert(id.to_string()) {
                return None;
            }
            let name = update.get("name").and_then(Value::as_str).unwrap_or("tool");
            let args = update.get("args").cloned().unwrap_or_default();
            Some(AntigravityEvent::Tool {
                id: id.to_string(),
                name: name.to_string(),
                detail: permissions::describe_tool_args(&args),
            })
        }
        "tool_call_update" => {
            if update.get("parentToolCallId").is_some() {
                return None;
            }
            // Only a terminal update carries the call's result; the
            // in-progress ones just repeat the call's own fields.
            let status = update.get("status").and_then(Value::as_str).unwrap_or("");
            if status != "completed" && status != "failed" {
                return None;
            }
            let id = update.get("toolCallId").and_then(Value::as_str)?;
            let text = update
                .get("rawOutput")
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| content_text(update.get("content")));
            Some(AntigravityEvent::ToolResult {
                id: id.to_string(),
                text,
                is_error: status == "failed",
            })
        }
        _ => None,
    }
}

/// Joins the text carried in a `tool_call_update`'s `content` array, for the
/// updates that name their result there instead of in `rawOutput`.
fn content_text(content: Option<&Value>) -> String {
    let Some(Value::Array(items)) = content else {
        return String::new();
    };
    items
        .iter()
        .filter_map(|item| {
            item.get("content")
                .and_then(|nested| nested.get("text"))
                .and_then(Value::as_str)
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Answers one `session/request_permission` ask: the user's verdict goes
/// back as the option the agent offered for it. A closed channel — the
/// conversation went away — denies.
async fn answer_permission(
    proc: &mut AgYProcess,
    request: &Value,
    channels: &mut Channels,
) -> Result<(), String> {
    let Some(id) = request.get("id").cloned() else {
        return Ok(());
    };
    let params = request.get("params").cloned().unwrap_or_default();
    let tool_call = params.get("toolCall").cloned().unwrap_or_default();
    let name = tool_call
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("a tool");
    let title = tool_call
        .get("title")
        .and_then(Value::as_str)
        .filter(|title| !title.trim().is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("Antigravity wants to use {name}"));
    let detail = permissions::describe_tool_args(
        tool_call
            .get("args")
            .or_else(|| tool_call.get("rawInput"))
            .unwrap_or(&Value::Null),
    );
    // The request's id, not the tool call's: the same call can be asked
    // about more than once, and answers match on the ask.
    let approval_id = id.to_string();
    let _ = channels
        .events
        .send(AntigravityEvent::Approval(ApprovalRequest {
            id: approval_id.clone(),
            title,
            detail,
        }));
    let allow = await_answer(&mut channels.answers, &approval_id).await;
    let options = params.get("options").and_then(Value::as_array);
    // ACP nests the decision under `result.outcome`; a flat verdict is not
    // recognized and reads as no answer at all, so the call would never run.
    let decision = match (allow, options) {
        (true, Some(options)) => option_id(options, "allow_once")
            .map(|option| json!({"outcome": "selected", "optionId": option})),
        (false, Some(options)) => option_id(options, "reject_once")
            .map(|option| json!({"outcome": "selected", "optionId": option})),
        _ => None,
    };
    let decision = decision.unwrap_or_else(|| json!({"outcome": "cancelled"}));
    proc.respond(id, json!({"outcome": decision})).await
}

/// The id of the first option the agent offered of exactly `kind`, or
/// `None`. It never falls back to a differently-kinded option, so a denial
/// can't land on an allow (and an allow can't land on a reject); a missing
/// kind becomes the non-allowing `cancelled` outcome.
fn option_id(options: &[Value], kind: &str) -> Option<String> {
    options
        .iter()
        .find(|option| option.get("kind").and_then(Value::as_str) == Some(kind))
        .and_then(|option| option.get("optionId").and_then(Value::as_str))
        .map(str::to_string)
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

    #[test]
    fn permission_modes_map_onto_execution_modes() {
        assert_eq!(execution_mode(Permissions::Supervised), "default");
        assert_eq!(execution_mode(Permissions::AllowEdits), "accept-edits");
        assert_eq!(execution_mode(Permissions::FullAccess), "default");
    }

    #[test]
    fn turn_updates_fold_text_and_first_tool_only() {
        let mut seen = HashSet::new();
        let chunk = json!({"params": {"update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": "hi"}}}});
        assert!(matches!(
            turn_update(&chunk, &mut seen),
            Some(AntigravityEvent::Delta(text)) if text == "hi"
        ));
        // Everything else carries no conversation content.
        let usage = json!({"params": {"update": {"sessionUpdate": "usage_update"}}});
        assert!(turn_update(&usage, &mut seen).is_none());

        let tool = |id: &str| json!({"params": {"update": {"sessionUpdate": "tool_call", "toolCallId": id, "name": "run_command", "args": {"CommandLine": "ls"}}}});
        assert!(matches!(
            turn_update(&tool("a"), &mut seen),
            Some(AntigravityEvent::Tool { name, detail, .. })
                if name == "run_command" && detail == "ls"
        ));
        // The same call updating, and a subagent's call, stay quiet.
        assert!(turn_update(&tool("a"), &mut seen).is_none());
        let nested = json!({"params": {"update": {"sessionUpdate": "tool_call", "toolCallId": "b", "parentToolCallId": "a", "name": "run_command"}}});
        assert!(turn_update(&nested, &mut seen).is_none());

        // A terminal update carries the call's result; an in-progress one,
        // and a subagent's, stay quiet.
        let update = |status: &str| json!({"params": {"update": {"sessionUpdate": "tool_call_update", "toolCallId": "a", "status": status, "rawOutput": "done"}}});
        assert!(matches!(
            turn_update(&update("completed"), &mut seen),
            Some(AntigravityEvent::ToolResult { text, is_error, .. })
                if text == "done" && !is_error
        ));
        assert!(turn_update(&update("in_progress"), &mut seen).is_none());
        let nested_result = json!({"params": {"update": {"sessionUpdate": "tool_call_update", "toolCallId": "b", "parentToolCallId": "a", "status": "completed", "rawOutput": "x"}}});
        assert!(turn_update(&nested_result, &mut seen).is_none());
    }

    #[test]
    fn approval_options_prefer_the_matching_kind() {
        let options = vec![
            json!({"optionId": "allow-always", "kind": "allow_always"}),
            json!({"optionId": "allow", "kind": "allow_once"}),
            json!({"optionId": "deny", "kind": "reject_once"}),
        ];
        assert_eq!(option_id(&options, "allow_once").as_deref(), Some("allow"));
        assert_eq!(option_id(&options, "reject_once").as_deref(), Some("deny"));
        // A kind the agent didn't offer matches nothing — no fallback to a
        // mismatched option, so a denial can never land on an allow.
        assert_eq!(option_id(&options, "ask_later"), None);
        let allow_only = vec![json!({"optionId": "allow", "kind": "allow_once"})];
        assert_eq!(option_id(&allow_only, "reject_once"), None);
        assert_eq!(option_id(&[], "allow_once"), None);
    }

    /// Drives one prompt to its end on the session runtime, answering every
    /// approval with `allow`, and returns the streamed text, whether the
    /// turn completed, any failure, the approvals asked, and the session id
    /// the agent assigned.
    fn answer_one_turn_deciding(
        session: &AntigravitySession,
        events: &mut mpsc::UnboundedReceiver<AntigravityEvent>,
        prompt: &str,
        allow: bool,
    ) -> (
        String,
        bool,
        Option<String>,
        Vec<ApprovalRequest>,
        Option<String>,
    ) {
        session.send(prompt);
        runtime().block_on(async {
            let mut text = String::new();
            let mut done = false;
            let mut failed = None;
            let mut approvals = Vec::new();
            let mut session_id = None;
            while let Some(event) = events.recv().await {
                match event {
                    AntigravityEvent::Delta(delta) => text.push_str(&delta),
                    AntigravityEvent::TurnDone => {
                        done = true;
                        break;
                    }
                    AntigravityEvent::Failed(err) => {
                        failed = Some(err);
                        break;
                    }
                    AntigravityEvent::TurnStart
                    | AntigravityEvent::Tool { .. }
                    | AntigravityEvent::ToolResult { .. } => {}
                    AntigravityEvent::Session(id) => session_id = Some(id),
                    AntigravityEvent::Approval(request) => {
                        session.answer(&request.id, allow);
                        approvals.push(request);
                    }
                }
            }
            (text, done, failed, approvals, session_id)
        })
    }

    /// Live test: a supervised session asks before running a command; a
    /// denial keeps the command from running while an approval lets it run,
    /// and under allow-edits a file write goes through unasked. The agent's
    /// own global allow rules can settle a call before it reaches the app, so
    /// the checks assume a stock permission setup. Run with:
    ///   cargo test -- --ignored
    #[test]
    #[ignore]
    fn approvals_follow_the_permission_mode() {
        let dir = std::env::temp_dir().join(format!(
            "multicoder-agy-approval-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let (session, mut events) =
            AntigravitySession::start(&dir, None, "low", None, Permissions::Supervised);
        let (_, done, failed, approvals, _) = answer_one_turn_deciding(
            &session,
            &mut events,
            "Use the run_command tool to run exactly: touch denied.txt. Do nothing else.",
            false,
        );
        drop(session);
        assert!(done, "the turn never completed: {failed:?}");
        assert!(
            approvals
                .iter()
                .any(|a| a.detail.contains("touch denied.txt")),
            "no approval asked for the command: {approvals:?}"
        );
        assert!(!dir.join("denied.txt").exists(), "a denied command ran");

        // An approval lets the command run: the verdict reaches the agent.
        let (session, mut events) =
            AntigravitySession::start(&dir, None, "low", None, Permissions::Supervised);
        let (_, done, failed, approvals, _) = answer_one_turn_deciding(
            &session,
            &mut events,
            "Use the run_command tool to run exactly: touch allowed.txt. Do nothing else.",
            true,
        );
        drop(session);
        assert!(done, "the turn never completed: {failed:?}");
        assert!(
            !approvals.is_empty(),
            "no approval asked for the command: {approvals:?}"
        );
        assert!(
            dir.join("allowed.txt").exists(),
            "an allowed command didn't run"
        );

        let (session, mut events) =
            AntigravitySession::start(&dir, None, "low", None, Permissions::AllowEdits);
        let (_, done, failed, approvals, _) = answer_one_turn_deciding(
            &session,
            &mut events,
            "Use the write_file tool to create notes.txt in the current folder containing the word hello. Do nothing else.",
            false,
        );
        drop(session);
        assert!(done, "the turn never completed: {failed:?}");
        assert!(approvals.is_empty(), "an edit asked first: {approvals:?}");
        assert!(dir.join("notes.txt").exists(), "the edit didn't run");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live smoke test: drives one real turn against the installed
    /// Antigravity CLI (needs `agy` on PATH and a signed-in account). Walks
    /// the catalog like the pi smoke test, since which model answers best
    /// depends on the machine. Run with:
    ///   cargo test -- --ignored
    #[test]
    #[ignore]
    fn session_answers_a_prompt() {
        let dir = std::env::temp_dir().join(format!("multicoder-agy-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let models = runtime()
            .block_on(list_models().recv())
            .expect("the model list closed without a result")
            .expect("list_models failed");
        assert!(!models.is_empty(), "the catalog lists no models");

        let mut problems = Vec::new();
        for model in models.iter().take(4) {
            let (session, mut events) = AntigravitySession::start(
                &dir,
                Some(&model.id),
                "low",
                None,
                Permissions::Supervised,
            );
            let (text, done, failed, _, session_id) = answer_one_turn_deciding(
                &session,
                &mut events,
                "Reply with exactly one word: pong",
                false,
            );
            // Dropping the session closes the prompt channel; the task takes
            // the CLI down with it.
            drop(session);

            if done && text.to_lowercase().contains("pong") {
                assert!(session_id.is_some(), "the agent named no session id");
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

    /// Live smoke test: a conversation continues after an app restart —
    /// restarting the session under the id the agent assigned resumes the
    /// transcript it persisted for that id, so the agent remembers turns
    /// from before the restart. Run with:
    ///   cargo test -- --ignored
    #[test]
    #[ignore]
    fn session_resumes_after_restart() {
        let dir =
            std::env::temp_dir().join(format!("multicoder-agy-resume-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let models = runtime()
            .block_on(list_models().recv())
            .expect("the model list closed without a result")
            .expect("list_models failed");
        assert!(!models.is_empty(), "the catalog lists no models");

        let mut problems = Vec::new();
        for model in models.iter().take(4) {
            // The "first app run": teach the session a word.
            let (session, mut events) = AntigravitySession::start(
                &dir,
                Some(&model.id),
                "low",
                None,
                Permissions::Supervised,
            );
            let (_first, done, failed, _, session_id) = answer_one_turn_deciding(
                &session,
                &mut events,
                "Remember this secret word: durian. Reply with exactly: OK",
                false,
            );
            // Dropping the session takes the CLI down, like an app restart.
            drop(session);
            let Some(session_id) = session_id else {
                problems.push(format!("{}: the agent named no session id", model.id));
                continue;
            };
            if !done {
                problems.push(match failed {
                    Some(err) => format!("{}: {err}", model.id),
                    None => format!("{}: the first turn never completed", model.id),
                });
                continue;
            }

            // The "second app run": resume the same id and ask for recall —
            // only the agent's persisted history can answer this, and the
            // prompt deliberately never names the word.
            let (session, mut events) = AntigravitySession::start(
                &dir,
                Some(&model.id),
                "low",
                Some(&session_id),
                Permissions::Supervised,
            );
            let (resumed, done, failed, _, _) = answer_one_turn_deciding(
                &session,
                &mut events,
                "What was the secret word I told you to remember? Reply with just that word, or UNKNOWN if I never told you.",
                false,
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

    /// Live smoke test: lists Antigravity's available models against the
    /// installed CLI (needs `agy` on PATH). Run with:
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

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

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use pi_codes::PiEvent as PiFrame;
use pi_codes::{InputDisposition, PiCliBuilder, PiMessage, PiRpcClient, RpcCommand};
use serde_json::Value;
use tokio::sync::mpsc;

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

/// The working directory for the catalog probe: an empty folder the app
/// owns, `~/.multicoder/pi-probe`.
///
/// pi scans its working directory at startup for project resources
/// (context files, `.pi/` config, skills). Running the probe in `~` made that
/// scan walk into `~/Music`, `~/Documents`, `~/Downloads` and the other
/// privacy-protected folders, and macOS attributes a child's file access to
/// the app that spawned it, so opening the model picker raised a burst of
/// TCC prompts naming MultiCoder. The catalog comes from pi's global config
/// and providers, not the working directory, so an empty folder lists the
/// same models. Falls back to the system temp dir when there is no home
/// directory or the folder can't be created. With no home there is no
/// writable place to anchor `.multicoder`; `/` would need root.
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
}

/// What the UI asks of a running session. Both kinds share one channel so
/// they apply in the order they were sent: a permission change made while
/// a turn runs takes effect for the prompts queued after it, never for the
/// turn already underway.
enum Command {
    Prompt(String),
    AllowEdits(bool),
}

/// pi's file-writing tools, which the conversation's edit switch gates. pi
/// has no approval prompt of its own — its tools always run — so the
/// switch works on the tool set instead: off excludes them, on adds them
/// back to the tools the session would run with.
const EDIT_TOOLS: &str = "edit,write";
const EDIT_TOOLS_ADDED: &str = "+edit,+write";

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
    /// `allow_edits` is the conversation's edit switch: off, the agent runs
    /// without pi's `edit` and `write` tools.
    pub fn start(
        workdir: &Path,
        provider: Option<&str>,
        model: Option<&str>,
        thinking: &str,
        session_id: &str,
        allow_edits: bool,
    ) -> (Self, mpsc::UnboundedReceiver<PiEvent>) {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (prompts_tx, prompts_rx) = mpsc::unbounded_channel();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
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
            allow_edits,
        };
        runtime().spawn(run_session(run, prompts_rx, events_tx));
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

    /// Flips the conversation's edit switch. pi fixes its tool set at
    /// spawn, so a change stops the running process once the turn in
    /// progress ends; the next prompt respawns it on the same session id,
    /// so the history carries over under the new tool set.
    pub fn set_allow_edits(&self, allow: bool) {
        let _ = self.commands.send(Command::AllowEdits(allow));
    }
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
/// whether its agent may edit files.
struct PiRun {
    workdir: PathBuf,
    provider: Option<String>,
    model: Option<String>,
    thinking: String,
    session_id: String,
    allow_edits: bool,
}

impl PiRun {
    /// Spawns `pi --mode rpc` for this run, under `session_id`. pi persists
    /// the session on disk under that id, so a spawn after an app restart —
    /// or after the process died — resumes the conversation's history
    /// instead of beginning over.
    async fn start_client(&self) -> Result<PiRpcClient, String> {
        if !self.workdir.exists() {
            return Err(format!(
                "pi couldn't start: the folder {} doesn't exist.",
                self.workdir.display()
            ));
        }
        let mut builder = PiCliBuilder::new()
            .thinking(&self.thinking)
            .working_directory(&self.workdir)
            .session_id(&self.session_id);
        // A resumed session starts from the tools it last had active, so
        // allowing edits adds the tools back explicitly rather than relying
        // on the defaults.
        builder = if self.allow_edits {
            builder.tools(EDIT_TOOLS_ADDED)
        } else {
            builder.exclude_tools(EDIT_TOOLS)
        };
        // Without a chosen pair the CLI resolves its own default model.
        if let (Some(provider), Some(model)) = (self.provider.as_deref(), self.model.as_deref()) {
            builder = builder.provider(provider).model(model);
        }
        match PiRpcClient::spawn(builder).await {
            Ok(client) => Ok(client),
            Err(err) => Err(format!("pi couldn't start: {err}")),
        }
    }
}

/// Owns the session's CLI process for the conversation's lifetime. Ends —
/// and takes the process down with it — when the UI drops the conversation,
/// closing the prompt channel.
async fn run_session(
    mut run: PiRun,
    mut commands: mpsc::UnboundedReceiver<Command>,
    events: mpsc::UnboundedSender<PiEvent>,
) {
    // The conversation's live pi process, kept between prompts so the
    // session's history carries over. The next prompt spawns a fresh one —
    // resuming the same persisted session — when this is `None`: after a
    // crash, a failed start, or a turn that broke.
    let mut client: Option<PiRpcClient> = None;
    while let Some(command) = commands.recv().await {
        match command {
            Command::Prompt(prompt) => answer_prompt(&mut client, &run, &prompt, &events).await,
            Command::AllowEdits(allow) => {
                if allow != run.allow_edits {
                    run.allow_edits = allow;
                    // The tool set is a spawn flag: stop the process so the
                    // next prompt respawns — on the same session — with the
                    // new one.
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
    client: &mut Option<PiRpcClient>,
    run: &PiRun,
    prompt: &str,
    events: &mpsc::UnboundedSender<PiEvent>,
) {
    for attempt in 0..=1 {
        let mut turn_client = match client.take() {
            Some(client) => client,
            None => match run.start_client().await {
                Ok(client) => client,
                Err(err) => {
                    let _ = events.send(PiEvent::Failed(err));
                    return;
                }
            },
        };
        match run_turn(&mut turn_client, prompt, events).await {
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
                    let _ = events.send(PiEvent::Failed(err));
                    return;
                }
            }
            Turn::Broken(err) => {
                let _ = events.send(PiEvent::Failed(err));
                // turn_client drops here and its `Drop` kills the CLI.
                return;
            }
        }
    }
}

/// Streams one turn's replies from the prompt ack to the CLI's `agent_end`.
///
/// Text arrives token by token as `message_update` frames carrying an
/// incremental `text_delta`. Tool activity is not shown yet. Provider
/// failures arrive as an assistant message with stop reason `error` —
/// reported, then the run is read to its end like any other.
async fn run_turn(
    client: &mut PiRpcClient,
    prompt: &str,
    events: &mpsc::UnboundedSender<PiEvent>,
) -> Turn {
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
        let _ = events.send(PiEvent::TurnDone);
        return Turn::Done;
    }
    let _ = events.send(PiEvent::TurnStart);
    loop {
        match client.next_event().await {
            Ok(Some(PiFrame::MessageUpdate {
                assistant_message_event,
                ..
            })) => {
                if assistant_message_event.get("type").and_then(|t| t.as_str())
                    == Some("text_delta")
                    && let Some(delta) = assistant_message_event
                        .get("delta")
                        .and_then(|d| d.as_str())
                {
                    let _ = events.send(PiEvent::Delta(delta.to_string()));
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
                    let _ = events.send(PiEvent::Failed(format!(
                        "pi hit an error: {}",
                        extra
                            .get("errorMessage")
                            .and_then(|e| e.as_str())
                            .unwrap_or("(no error message)")
                    )));
                }
            }
            Ok(Some(PiFrame::AgentEnd { .. })) => {
                let _ = events.send(PiEvent::TurnDone);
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
        session.send(prompt);
        runtime().block_on(async {
            let mut text = String::new();
            let mut done = false;
            let mut failed = None;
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
                    PiEvent::TurnStart => {}
                }
            }
            (text, done, failed)
        })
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
                false,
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
                false,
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
                false,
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

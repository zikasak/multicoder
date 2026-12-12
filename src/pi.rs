//! Wires the [`pi-codes`](https://github.com/meawoppl/rust-code-agent-sdks)
//! async RPC client into the app: one long-lived `pi --mode rpc` session
//! per conversation, driven on a dedicated tokio runtime thread and
//! streamed back to the UI over channels.
//!
//! Mirrors [`crate::claude`]: the runtime's worker thread owns the session
//! task, which drives the [`PiRpcClient`] without any `block_on` from the
//! app and pushes [`PiEvent`]s through an unbounded channel; the UI task
//! awaits them with `recv().await`. The session keeps its pi process alive
//! between prompts, so the conversation's history carries over; a crash or
//! a failed start means the next prompt spawns a fresh session.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};

use pi_codes::PiEvent as PiFrame;
use pi_codes::{InputDisposition, PiCliBuilder, PiMessage, PiRpcClient, RpcCommand};
use tokio::sync::mpsc;

/// The provider and model pi sessions run on. Pinned explicitly because
/// pi's RPC-mode default resolution lands on the anthropic account, whose
/// rate limit these turns routinely exceed; omlx is the local server that
/// answers them.
const PI_PROVIDER: &str = "omlx";
const PI_MODEL: &str = "Qwen4-35B-A3B-oQ3e-mtp-coherent";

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
    prompts: mpsc::UnboundedSender<String>,
}

impl PiSession {
    /// Starts a session whose agent works in `workdir`. The CLI process
    /// spawns lazily, on the first prompt. Returns the handle plus the event
    /// stream for the UI to listen on.
    pub fn start(workdir: &Path) -> (Self, mpsc::UnboundedReceiver<PiEvent>) {
        static NEXT_ID: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let (prompts_tx, prompts_rx) = mpsc::unbounded_channel();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let workdir = workdir.to_path_buf();
        runtime().spawn(run_session(workdir, prompts_rx, events_tx));
        (
            Self {
                id,
                prompts: prompts_tx,
            },
            events_rx,
        )
    }

    /// Queues the next prompt. Prompts arriving while a turn is running wait
    /// in the channel; the session answers them in order.
    pub fn send(&self, text: &str) {
        let _ = self.prompts.send(text.to_string());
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

/// Owns the session's CLI process for the conversation's lifetime. Ends —
/// and takes the process down with it — when the UI drops the conversation,
/// closing the prompt channel.
async fn run_session(
    workdir: PathBuf,
    mut prompts: mpsc::UnboundedReceiver<String>,
    events: mpsc::UnboundedSender<PiEvent>,
) {
    // The conversation's live pi process, kept between prompts so the
    // session's history carries over. The next prompt spawns a fresh one
    // when this is `None` — after a crash, a failed start, or a turn that
    // broke.
    let mut client: Option<PiRpcClient> = None;
    while let Some(prompt) = prompts.recv().await {
        answer_prompt(&mut client, &workdir, &prompt, &events).await;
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
    workdir: &Path,
    prompt: &str,
    events: &mpsc::UnboundedSender<PiEvent>,
) {
    for attempt in 0..=1 {
        let mut turn_client = match client.take() {
            Some(client) => client,
            None => match start_client(workdir).await {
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

/// Spawns `pi --mode rpc` for the conversation, working in `workdir`, on
/// the pinned [`PI_PROVIDER`]/[`PI_MODEL`]. The session stays in memory
/// (`--no-session`): the history lives as long as the process, mirroring
/// how the Claude session behaves across restarts.
async fn start_client(workdir: &Path) -> Result<PiRpcClient, String> {
    if !workdir.exists() {
        return Err(format!(
            "pi couldn't start: the folder {} doesn't exist.",
            workdir.display()
        ));
    }
    let builder = PiCliBuilder::new()
        .no_session(true)
        .provider(PI_PROVIDER)
        .model(PI_MODEL)
        .working_directory(workdir);
    match PiRpcClient::spawn(builder).await {
        Ok(client) => Ok(client),
        Err(err) => Err(format!("pi couldn't start: {err}")),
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

    /// Live smoke test: drives one real turn against the installed pi CLI
    /// (needs `pi` on PATH — Node 22+ — and the omlx provider's server up).
    /// Run with:
    ///   cargo test -- --ignored
    #[test]
    #[ignore]
    fn session_answers_a_prompt() {
        let dir = std::env::temp_dir().join(format!("multicoder-pi-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (session, mut events) = PiSession::start(&dir);
        session.send("Reply with exactly one word: pong");

        let (text, done) = runtime().block_on(async {
            let mut text = String::new();
            let mut done = false;
            while let Some(event) = events.recv().await {
                match event {
                    PiEvent::Delta(delta) => text.push_str(&delta),
                    PiEvent::TurnDone => {
                        done = true;
                        break;
                    }
                    PiEvent::Failed(err) => panic!("session failed: {err}"),
                    PiEvent::TurnStart => {}
                }
            }
            (text, done)
        });
        // Dropping the session closes the prompt channel; the task takes the
        // CLI down with it.
        drop(session);

        assert!(done, "the turn never completed");
        assert!(
            text.to_lowercase().contains("pong"),
            "no pong in the reply: {text:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}

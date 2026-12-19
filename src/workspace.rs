//! The root view: a sidebar listing projects and their conversations on the
//! left and, in the center, the selected conversation with a prompt pinned
//! below it.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use claude_codes::{ClaudeModel, EffortLevel};
use gpui::{
    AnyElement, App, Bounds, ClipboardItem, Context, DefiniteLength, Entity, EntityId, FocusHandle,
    Focusable, KeystrokeEvent, MouseButton, MouseDownEvent, PathPromptOptions, Pixels, Point,
    PromptLevel, ScrollHandle, SharedString, TitlebarOptions, Window, WindowBounds, WindowOptions,
    actions, anchored, deferred, div, point, prelude::*, px, rgb, size,
};
use tokio::sync::mpsc;
use uuid::Uuid;

use crate::antigravity::{self, AntigravityEvent, AntigravityModel, AntigravitySession};
use crate::claude::{ClaudeEvent, ClaudeSession};
use crate::git;
use crate::markdown;
use crate::mentions::{self, MentionListData, MentionRow, mention_list};
use crate::permissions::{ApprovalRequest, Permissions};
use crate::pi::{self, PiEvent, PiModel, PiSession};
use crate::questions::QuestionRequest;
use crate::scrollbar::{Scrollbar, ScrollbarState};
use crate::selectable::{TextRenderContext, TextSelectionStore, resolve_selection};
use crate::settings::{DEFAULT_BRANCH_PREFIX, Defaults, SettingsView};
use crate::store::{Store, StoredAgent, StoredMessageKind, StoredRole, StoredWorktree};
use crate::text_area::{
    MentionKey, MentionKeyEvent, MentionTrigger, ModalModelRow, ModalRail, ModelModalData,
    RailState, SearchField, Submitted, TextArea, ThinkingEffort, ToggleSelector, model_modal,
};
use crate::updater::{self, ReleaseInfo, UpdateEvent, UpdateState};
use crate::worktree::{self, Removal};
use rand::distr::{Alphanumeric, SampleString};

actions!(workspace, [SubmitQuestion]);

/// The question card's key context: Enter submits the user's answer.
pub(crate) const QUESTION_KEY_CONTEXT: &str = "QuestionCard";

const CONTENT_MAX_WIDTH: f32 = 720.;
const SCROLLBAR_WIDTH: f32 = 12.;
/// Prompt height cap (fraction of the window) when it stands alone...
const PROMPT_MAX_HEIGHT_ALONE: f32 = 0.7;
/// ...and when it shares the column with a conversation.
const PROMPT_MAX_HEIGHT_WITH_CONVERSATION: f32 = 0.4;
/// Sidebar titles taken from the first message are cut to this many characters.
const TITLE_MAX_CHARS: usize = 60;
/// Tool blocks show a slice of the call and of what came back — tool
/// output can be whole files — cut here, in characters.
const TOOL_DETAIL_MAX_CHARS: usize = 200;
const TOOL_RESULT_MAX_CHARS: usize = 600;
const WORKTREE_GLYPH: &str = "⑂";
/// How close to the bottom, in pixels, the conversation must be for
/// streamed content to keep pulling it down. Scroll offsets round to two
/// decimals and trackpad scrolling stops within a fraction of a pixel.
const AT_END_TOLERANCE: Pixels = px(0.5);

#[derive(Clone, Copy, PartialEq)]
enum Role {
    User,
    Assistant,
}

/// What an assistant block holds. Blocks stay in the order the agent
/// produced them — a thinking block after a reply renders after it.
#[derive(Clone, Copy, PartialEq)]
enum BlockKind {
    /// The reply text itself.
    Text,
    /// A piece of the agent's reasoning.
    Thinking,
    /// A tool call, named by the tool the agent invoked.
    Tool,
}

impl From<BlockKind> for StoredMessageKind {
    fn from(kind: BlockKind) -> Self {
        match kind {
            BlockKind::Text => Self::Text,
            BlockKind::Thinking => Self::Thinking,
            BlockKind::Tool => Self::Tool,
        }
    }
}

impl From<StoredMessageKind> for BlockKind {
    fn from(kind: StoredMessageKind) -> Self {
        match kind {
            StoredMessageKind::Text => Self::Text,
            StoredMessageKind::Thinking => Self::Thinking,
            StoredMessageKind::Tool => Self::Tool,
        }
    }
}

/// One block of a conversation: a user prompt, or one piece of the
/// agent's output.
struct Message {
    role: Role,
    /// Which kind of block this is; user messages are text.
    kind: BlockKind,
    text: SharedString,
}

/// One piece of the agent's output while its turn streams: what the
/// block holds and the text accumulated for it so far.
struct StreamBlock {
    kind: BlockKind,
    text: String,
    /// Tool blocks only: the backend's id for the call, so its result
    /// finds this block; cleared once the result lands.
    tool_id: Option<String>,
}

/// Which coding agent drives a conversation.
#[derive(Clone, Copy, PartialEq)]
enum AgentKind {
    /// Claude Code, through `claude-codes`.
    Claude,
    /// The pi coding agent, through `pi-codes`.
    Pi,
    /// Google Antigravity, through its `agy acp` Agent Client Protocol.
    Antigravity,
}

impl AgentKind {
    fn label(self) -> &'static str {
        match self {
            Self::Claude => "Claude",
            Self::Pi => "Pi",
            Self::Antigravity => "Antigravity",
        }
    }
}

/// The model a conversation runs when its agent starts.
#[derive(Clone, PartialEq)]
pub(crate) enum AgentModel {
    /// A Claude Code model, chosen from the CLI's model list.
    Claude {
        model: ClaudeModel,
        thinking: ThinkingEffort,
    },
    /// A pi model, named by its provider and model id.
    Pi {
        provider: SharedString,
        model: SharedString,
        thinking: ThinkingEffort,
    },
    /// An Antigravity model, named by the slug its session reports.
    Antigravity {
        model: SharedString,
        thinking: ThinkingEffort,
    },
}

impl AgentModel {
    /// A short label naming the model, for the header badge.
    fn label(&self) -> SharedString {
        match self {
            Self::Claude { model, .. } => model.display_name().into(),
            Self::Pi { model, .. } | Self::Antigravity { model, .. } => model.clone(),
        }
    }

    /// The thinking effort this model runs with.
    pub(crate) fn thinking(&self) -> ThinkingEffort {
        match self {
            Self::Claude { thinking, .. }
            | Self::Pi { thinking, .. }
            | Self::Antigravity { thinking, .. } => *thinking,
        }
    }

    /// Which agent backend this model runs.
    fn kind(&self) -> AgentKind {
        match self {
            Self::Claude { .. } => AgentKind::Claude,
            Self::Pi { .. } => AgentKind::Pi,
            Self::Antigravity { .. } => AgentKind::Antigravity,
        }
    }

    /// The same model with a different thinking effort.
    pub(crate) fn with_thinking(&self, thinking: ThinkingEffort) -> Self {
        match self {
            Self::Claude { model, .. } => Self::Claude {
                model: model.clone(),
                thinking,
            },
            Self::Pi {
                provider, model, ..
            } => Self::Pi {
                provider: provider.clone(),
                model: model.clone(),
                thinking,
            },
            Self::Antigravity { model, .. } => Self::Antigravity {
                model: model.clone(),
                thinking,
            },
        }
    }
}

/// What the prompt's model selector chip shows for a model: the provider
/// serving it, its name, and the thinking effort in use.
fn selector_info(model: &AgentModel) -> (SharedString, SharedString, ThinkingEffort) {
    match model {
        AgentModel::Claude { model, thinking } => {
            ("Claude".into(), model.display_name().into(), *thinking)
        }
        AgentModel::Pi {
            provider,
            model,
            thinking,
        } => (provider.clone(), model.clone(), *thinking),
        AgentModel::Antigravity { model, thinking } => {
            ("Antigravity".into(), model.clone(), *thinking)
        }
    }
}

/// The Claude CLI effort level for a thinking effort. `Off` leaves the CLI's
/// default — no extended thinking — in place.
fn claude_effort(thinking: ThinkingEffort) -> Option<EffortLevel> {
    match thinking {
        ThinkingEffort::Off => None,
        ThinkingEffort::Low => Some(EffortLevel::Low),
        ThinkingEffort::Medium => Some(EffortLevel::Medium),
        ThinkingEffort::High => Some(EffortLevel::High),
        ThinkingEffort::ExtraHigh => Some(EffortLevel::Xhigh),
    }
}

/// The pi CLI thinking level for a thinking effort.
fn pi_thinking_level(thinking: ThinkingEffort) -> &'static str {
    match thinking {
        ThinkingEffort::Off => "off",
        ThinkingEffort::Low => "low",
        ThinkingEffort::Medium => "medium",
        ThinkingEffort::High => "high",
        ThinkingEffort::ExtraHigh => "xhigh",
    }
}

/// The Antigravity thinking level for a thinking effort. Antigravity
/// offers no `off` — its lowest level is `low`, which `Off` runs at.
fn agy_thinking_level(thinking: ThinkingEffort) -> &'static str {
    match thinking {
        ThinkingEffort::Off | ThinkingEffort::Low => "low",
        ThinkingEffort::Medium => "medium",
        ThinkingEffort::High => "high",
        ThinkingEffort::ExtraHigh => "xhigh",
    }
}

/// The state of pi's model catalog while the model picker fills.
#[derive(Clone)]
pub(crate) enum PiModelsState {
    NotLoaded,
    Loading,
    Loaded(Vec<PiModel>),
    Failed(String),
}

/// The state of Antigravity's model catalog while the model picker fills.
#[derive(Clone)]
pub(crate) enum AntigravityModelsState {
    NotLoaded,
    Loading,
    Loaded(Vec<AntigravityModel>),
    Failed(String),
}

/// A conversation's running agent session, whichever backend drives it.
/// Cheap to clone: the payload is a channel sender.
#[derive(Clone)]
enum Backend {
    Claude(ClaudeSession),
    Pi(PiSession),
    Antigravity(AntigravitySession),
}

impl Backend {
    /// Matches streamed events back to the conversation that owns them.
    /// Each backend's sessions number independently, so events are matched
    /// on kind as well as id.
    fn id(&self) -> usize {
        match self {
            Self::Claude(session) => session.id,
            Self::Pi(session) => session.id,
            Self::Antigravity(session) => session.id,
        }
    }

    /// Which agent backend this session runs.
    fn kind(&self) -> AgentKind {
        match self {
            Self::Claude(_) => AgentKind::Claude,
            Self::Pi(_) => AgentKind::Pi,
            Self::Antigravity(_) => AgentKind::Antigravity,
        }
    }

    /// Queues the next prompt for the backend.
    fn send(&self, text: &str) {
        match self {
            Self::Claude(session) => session.send(text),
            Self::Pi(session) => session.send(text),
            Self::Antigravity(session) => session.send(text),
        }
    }

    /// Passes the conversation's permission mode on to the running session.
    fn set_permissions(&self, permissions: Permissions) {
        match self {
            Self::Claude(session) => session.set_permissions(permissions),
            Self::Pi(session) => session.set_permissions(permissions),
            Self::Antigravity(session) => session.set_permissions(permissions),
        }
    }

    /// Allows or denies a tool call the session is waiting on.
    fn answer(&self, id: &str, allow: bool) {
        match self {
            Self::Claude(session) => session.answer(id, allow),
            Self::Pi(session) => session.answer(id, allow),
            Self::Antigravity(session) => session.answer(id, allow),
        }
    }

    /// Passes the user's answers to a question the session is waiting on.
    fn answer_question(&self, id: &str, answers: Vec<String>) {
        match self {
            Self::Claude(session) => session.answer_question(id, answers),
            Self::Pi(session) => session.answer_question(id, answers),
            // Antigravity speaks a protocol without mid-turn questions, so
            // no question ever reaches it.
            Self::Antigravity(_) => {}
        }
    }

    /// Skips a question the session is waiting on.
    fn skip_question(&self, id: &str) {
        match self {
            Self::Claude(session) => session.skip_question(id),
            Self::Pi(session) => session.skip_question(id),
            Self::Antigravity(_) => {}
        }
    }
}

/// A conversation's agent event stream, from whichever backend drives it.
enum AgentStream {
    Claude(mpsc::UnboundedReceiver<ClaudeEvent>),
    Pi(mpsc::UnboundedReceiver<PiEvent>),
    Antigravity(mpsc::UnboundedReceiver<AntigravityEvent>),
}

impl AgentStream {
    /// The next event from the stream, tagged with its backend.
    async fn recv(&mut self) -> Option<AgentEvent> {
        match self {
            Self::Claude(events) => events.recv().await.map(AgentEvent::Claude),
            Self::Pi(events) => events.recv().await.map(AgentEvent::Pi),
            Self::Antigravity(events) => events.recv().await.map(AgentEvent::Antigravity),
        }
    }
}

/// An agent event from any backend, folded into the conversation.
enum AgentEvent {
    Claude(ClaudeEvent),
    Pi(PiEvent),
    Antigravity(AntigravityEvent),
}

/// Where a conversation's agent works.
enum Workdir {
    /// Directly in the project folder.
    Project,
    /// In a git worktree of the project, on its own branch, cut from
    /// `source`.
    Worktree {
        path: PathBuf,
        branch: SharedString,
        source: WorktreeSource,
    },
}

/// Where a conversation's worktree branches off.
#[derive(Clone, PartialEq)]
enum WorktreeSource {
    /// The repository's default branch on origin, e.g. `origin/main`.
    Origin,
    /// Whatever the project folder has checked out right now.
    Checkout,
    /// A named branch of the project.
    Branch(String),
}

impl WorktreeSource {
    /// The label the picker shows for this source.
    fn label(&self) -> SharedString {
        match self {
            Self::Origin => "origin (default branch)".into(),
            Self::Checkout => "current checkout".into(),
            Self::Branch(name) => name.clone().into(),
        }
    }

    /// The store's spelling of the source.
    fn to_stored(&self) -> String {
        match self {
            Self::Origin => "origin".to_string(),
            Self::Checkout => "checkout".to_string(),
            Self::Branch(name) => format!("branch:{name}"),
        }
    }

    /// A stored source back to its runtime form; anything unknown — and
    /// the empty string of rows written before the column — reads as the
    /// default.
    fn from_stored(stored: &str) -> Self {
        match stored {
            "checkout" => Self::Checkout,
            _ => stored
                .strip_prefix("branch:")
                .filter(|name| !name.is_empty())
                .map(|name| Self::Branch(name.to_string()))
                .unwrap_or(Self::Origin),
        }
    }
}

/// The worktree source dropdown under the picker, when it is open.
enum WorktreeMenu {
    Closed,
    /// Fetching this project's branches for the dropdown's list.
    Loading(PathBuf),
    /// The dropdown is open over these branches.
    Open(Vec<String>),
    /// The branch fetch failed; the dropdown says so.
    Failed(String),
}

/// A worktree check-out started for a conversation's first prompt: where
/// it lands and what it is cut from. The prompts waiting for it live on
/// the conversation.
struct WorktreeStart {
    db_id: i64,
    path: PathBuf,
    branch: String,
    source: WorktreeSource,
    project_path: PathBuf,
}

/// The user's in-progress answers to a pending [`QuestionRequest`]: the
/// options picked and the text typed for each of its questions. Typed text
/// wins over picks at send, and picking an option clears that question's
/// text — the last action is the answer.
#[derive(Default)]
struct QuestionState {
    /// The picked option labels per question; empty where nothing is picked.
    picks: Vec<Vec<String>>,
    /// One free-text field per question.
    fields: Vec<Entity<SearchField>>,
}

struct Conversation {
    /// The conversation's row in the store, or 0 when the store is
    /// disabled and nothing is persisted.
    db_id: i64,
    title: SharedString,
    workdir: Workdir,
    /// Whether the conversation runs in a worktree. A pending choice
    /// until the first prompt checks one out; fixed once the conversation
    /// has started.
    worktree: bool,
    /// Where the worktree will branch off; only consulted until it
    /// exists.
    worktree_source: WorktreeSource,
    /// The prefix its worktree branch is named under, copied from the
    /// defaults when the conversation is created, the way the worktree
    /// choice is: a later settings change does not reach a conversation
    /// that has not started yet.
    branch_prefix: String,
    /// A `git worktree add` running for the first prompt.
    worktree_creating: bool,
    /// Prompts that arrived while the worktree was being created. They
    /// wait for the check-out and are sent in order once the session
    /// starts; a failed attempt leaves them waiting for the next one.
    queued_prompts: Vec<String>,
    messages: Vec<Message>,
    /// Which coding agent the conversation runs when it starts.
    agent_kind: AgentKind,
    /// The model that agent runs when the conversation starts.
    model: AgentModel,
    /// The id of the CLI session this conversation's agent runs under. The
    /// CLIs persist their sessions on disk under these ids, so a start after
    /// a restart resumes the agent's own history instead of beginning over.
    /// `None` until the conversation's first prompt.
    agent_session_id: Option<String>,
    /// What the agent may do without asking. Unlike the model, it can
    /// change mid-conversation — the session picks it up before the next
    /// prompt.
    permissions: Permissions,
    /// Tool calls the agent is waiting on the user for, oldest first.
    approvals: Vec<ApprovalRequest>,
    /// Questions the agent asked the user and waits on, oldest first.
    questions: Vec<QuestionRequest>,
    /// The user's in-progress answers to the oldest pending question.
    question_state: Option<QuestionState>,
    /// The conversation's agent session, started with its first prompt.
    agent: Option<Backend>,
    /// The blocks the turn in progress has produced so far, in the order
    /// the agent made them. `None` when no turn is running; an empty list
    /// while the agent works before its first block arrives.
    blocks: Option<Vec<StreamBlock>>,
    /// The model the CLI reports it is really running — the selected alias
    /// resolved to a concrete model — once its first response names it.
    reported_model: Option<SharedString>,
    scroll_handle: ScrollHandle,
    scrollbar: ScrollbarState,
    /// Each conversation keeps its own draft, cursor and selection.
    prompt: Entity<TextArea>,
}

impl Conversation {
    /// A conversation that has not started: `model` is what its agent runs
    /// until the picker changes it, and the prompt's selector chip is
    /// openable because nothing is fixed yet.
    fn new(
        title: impl Into<SharedString>,
        messages: Vec<Message>,
        model: AgentModel,
        cx: &mut App,
    ) -> Self {
        // Keep the prompt from crowding out the conversation above it.
        let max_height = if messages.is_empty() {
            PROMPT_MAX_HEIGHT_ALONE
        } else {
            PROMPT_MAX_HEIGHT_WITH_CONVERSATION
        };
        let prompt = cx.new(|cx| {
            let mut prompt = TextArea::new("Describe what you want to build…", cx);
            prompt.set_max_height_fraction(max_height, cx);
            prompt.set_submittable(true, cx);
            prompt
        });
        let agent_kind = model.kind();
        let (provider, name, thinking) = selector_info(&model);
        prompt.update(cx, |prompt, cx| {
            prompt.set_selector_info(provider, name, thinking, true, cx)
        });
        Self {
            db_id: 0,
            title: title.into(),
            workdir: Workdir::Project,
            worktree: false,
            worktree_source: WorktreeSource::Origin,
            branch_prefix: DEFAULT_BRANCH_PREFIX.to_string(),
            worktree_creating: false,
            queued_prompts: Vec::new(),
            messages,
            agent_kind,
            model,
            agent_session_id: None,
            permissions: Permissions::default(),
            approvals: Vec::new(),
            questions: Vec::new(),
            question_state: None,
            agent: None,
            blocks: None,
            reported_model: None,
            scroll_handle: ScrollHandle::new(),
            scrollbar: ScrollbarState::default(),
            prompt,
        }
    }

    fn untitled(defaults: &Defaults, cx: &mut App) -> Self {
        // The conversation begins on the defaults; its own pickers change
        // them from here on.
        let mut conversation =
            Self::new("New conversation", Vec::new(), defaults.agent.clone(), cx);
        conversation.permissions = defaults.permissions;
        conversation.worktree = defaults.worktree;
        conversation.branch_prefix = defaults.branch_prefix.clone();
        conversation
    }

    fn in_worktree(
        mut self,
        path: PathBuf,
        branch: impl Into<SharedString>,
        source: WorktreeSource,
    ) -> Self {
        self.workdir = Workdir::Worktree {
            path,
            branch: branch.into(),
            source,
        };
        self
    }

    /// Marks the conversation as running in a worktree, the way a stored
    /// worktree or the picker's choice does.
    fn with_worktree(mut self) -> Self {
        self.worktree = true;
        self
    }

    /// Folds one streamed piece into the turn in progress: a delta of
    /// the kind just seen grows the last block, and anything else starts
    /// a new one, so the blocks keep the order the agent produced them
    /// in. Tool calls bypass this — [`Self::push_tool`] opens those — and
    /// the guard keeps them from merging if that ever changes.
    fn push_stream(&mut self, kind: BlockKind, text: &str) {
        if text.is_empty() {
            return;
        }
        let blocks = self.blocks.get_or_insert_with(Vec::new);
        let grows_last =
            kind != BlockKind::Tool && blocks.last().is_some_and(|last| last.kind == kind);
        if grows_last {
            if let Some(last) = blocks.last_mut() {
                last.text.push_str(text);
            }
        } else {
            blocks.push(StreamBlock {
                kind,
                text: text.to_string(),
                tool_id: None,
            });
        }
    }

    /// Whether the conversation is scrolled to its very end. The handle's
    /// offset tracks the user's scrolling as it happens, while
    /// `max_offset` only catches up at the next layout, so content that
    /// just arrived does not pull the end out of view.
    fn at_end(&self) -> bool {
        let max_offset = self.scroll_handle.max_offset().y;
        -self.scroll_handle.offset().y >= max_offset - AT_END_TOLERANCE
    }

    /// Follows the stream only while the end is on screen — the user
    /// scrolling up through a response must not be yanked back down.
    fn autoscroll_to_end(&mut self) {
        if self.at_end() {
            self.scroll_handle.scroll_to_bottom();
        }
    }

    /// Opens a tool call block: the tool's name with a readable summary of
    /// the call beneath it, cut to what a block shows, and the call's id so
    /// its result finds the block when it lands.
    fn push_tool(&mut self, id: String, name: String, detail: String) {
        let blocks = self.blocks.get_or_insert_with(Vec::new);
        let mut text = name;
        if !detail.is_empty() {
            text.push('\n');
            text.push_str(&clip_text(&detail, TOOL_DETAIL_MAX_CHARS));
        }
        blocks.push(StreamBlock {
            kind: BlockKind::Tool,
            text,
            tool_id: Some(id),
        });
    }

    /// Appends a tool call's result to the block its id names — the last
    /// one still waiting, so parallel calls stay matched — cut to what a
    /// block shows. Results for calls the conversation no longer shows
    /// land nowhere.
    fn apply_tool_result(&mut self, id: String, result: String, is_error: bool) {
        let Some(blocks) = self.blocks.as_mut() else {
            return;
        };
        let Some(block) = blocks
            .iter_mut()
            .rev()
            .find(|block| block.tool_id.as_deref() == Some(id.as_str()))
        else {
            return;
        };
        block.tool_id = None;
        let result = clip_text(&result, TOOL_RESULT_MAX_CHARS);
        let line = if is_error {
            if result.trim().is_empty() {
                "⚠ failed".to_string()
            } else {
                format!("⚠ {result}")
            }
        } else {
            result
        };
        if line.trim().is_empty() {
            return;
        }
        block.text.push('\n');
        block.text.push_str(&line);
    }

    /// The folder the conversation's agent works in.
    fn path<'a>(&'a self, project_path: &'a Path) -> &'a Path {
        match &self.workdir {
            Workdir::Project => project_path,
            Workdir::Worktree { path, .. } => path,
        }
    }
}

struct Project {
    /// The project's row in the store, or 0 when the store is disabled.
    db_id: i64,
    name: SharedString,
    path: PathBuf,
    /// Most recent first.
    conversations: Vec<Conversation>,
    expanded: bool,
}

impl Project {
    /// A project is named after its folder.
    fn new(db_id: i64, path: PathBuf, conversations: Vec<Conversation>) -> Self {
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.display().to_string());
        Self {
            db_id,
            name: name.into(),
            path,
            conversations,
            expanded: true,
        }
    }
}

/// A conversation title from its first message: the first line, shortened.
fn title_from(text: &str) -> SharedString {
    let line = text.lines().next().unwrap_or(text).trim();
    if line.chars().count() > TITLE_MAX_CHARS {
        let cut: String = line.chars().take(TITLE_MAX_CHARS - 1).collect();
        format!("{}…", cut.trim_end()).into()
    } else {
        line.to_string().into()
    }
}

/// Cuts text to at most `max` characters, marking the cut.
fn clip_text(text: &str, max: usize) -> String {
    if text.chars().count() > max {
        let cut: String = text.chars().take(max).collect();
        format!("{cut}…")
    } else {
        text.to_string()
    }
}

fn home_dir() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

/// Where conversations that run in a worktree check out the project.
fn worktree_path(project: &Project, branch: &str) -> PathBuf {
    let leaf = branch.rsplit('/').next().unwrap_or(branch);
    worktree::root().join(project.name.as_ref()).join(leaf)
}

/// The length of the random suffix in a worktree branch's name.
const BRANCH_SUFFIX_LEN: usize = 16;

/// Names a new worktree branch: the configured prefix over 16 random
/// letters and digits, so branches never collide and carry no meaning of
/// their own.
fn worktree_branch(prefix: &str) -> String {
    let prefix = git_safe_branch_prefix(prefix);
    let suffix = Alphanumeric.sample_string(&mut rand::rng(), BRANCH_SUFFIX_LEN);
    format!("{prefix}/{suffix}")
}

/// The filesystem limit one ref component must stay under: loose refs
/// live as file names under `refs/heads/`, and the common filesystems
/// cap a single name at 255 bytes.
const MAX_REF_COMPONENT_BYTES: usize = 255;

/// The budget for the whole prefix: a filesystem's path limit bounds the
/// ref's full path, so a prefix of many components is kept only as far
/// as it fits, never cutting a component in half.
const MAX_PREFIX_BYTES: usize = 255;

/// Repairs one ref component: git rejects a component that begins with
/// a dot or ends in `.lock`, so the offending part goes.
fn repair_ref_component(component: &str) -> &str {
    let component = component.strip_prefix('.').unwrap_or(component);
    let mut component = component;
    while let Some(stripped) = component.strip_suffix(".lock") {
        component = stripped;
    }
    component
}

/// Normalizes a user-chosen prefix into a branch name git accepts:
/// forbidden characters — whitespace, control characters and `~^:?*[\` —
/// become dashes, `..` and `//` collapse, `@{` loses its brace,
/// components over the filesystem's 255-byte name limit are cut back,
/// components git rejects on their own — one beginning with a dot or
/// ending in `.lock` — lose the offending part, dropping any component
/// left empty, and a prefix of many components keeps only what fits its
/// total budget. The name also loses any leading dash, which git's CLI
/// reads as a switch; a prefix left with nothing usable falls back to
/// the default.
fn git_safe_branch_prefix(prefix: &str) -> String {
    let mut out = String::with_capacity(prefix.len());
    for c in prefix.trim().chars() {
        let c = if c.is_control() || c.is_whitespace() || "~^:?*[\\".contains(c) {
            '-'
        } else {
            c
        };
        if (c == '.' || c == '/') && out.ends_with(c) {
            continue;
        }
        out.push(c);
    }
    let out = out.replace("@{", "@-");
    let repaired: Vec<String> = out
        .split('/')
        .map(|component| {
            // A component over the filesystem's per-name limit would
            // make git fail to create the ref's directory; cut it back
            // on a character boundary, then repair what the cut
            // exposed.
            let mut end = component.len().min(MAX_REF_COMPONENT_BYTES);
            while !component.is_char_boundary(end) {
                end -= 1;
            }
            repair_ref_component(&component[..end]).to_string()
        })
        .filter(|component| !component.is_empty())
        .collect();
    let mut kept: Vec<String> = Vec::new();
    let mut used = 0;
    for component in repaired {
        let cost = component.len() + usize::from(!kept.is_empty());
        if used + cost > MAX_PREFIX_BYTES {
            break;
        }
        used += cost;
        kept.push(component);
    }
    // The trim also covers the slash or dot a stripped leading dash can
    // expose, as in `/-/foo`.
    let joined = kept.join("/");
    let out = joined.trim_start_matches(['-', '/', '.']);
    if out.is_empty() {
        return DEFAULT_BRANCH_PREFIX.to_string();
    }
    out.to_string()
}

/// Abbreviates the home directory to `~` for display.
fn display_path(path: &Path) -> SharedString {
    match path.strip_prefix(home_dir()) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".into(),
        Ok(rest) => format!("~/{}", rest.display()).into(),
        Err(_) => path.display().to_string().into(),
    }
}

/// One model row the picker offers, resolved to what it would run.
struct ModalChoice {
    agent: AgentKind,
    claude: Option<ClaudeModel>,
    /// The pi provider id, model id, and whether the model reasons.
    pi: Option<(SharedString, SharedString, bool)>,
    /// The Antigravity model slug, when the row is an Antigravity model.
    agy: Option<SharedString>,
    row: ModalModelRow,
}

/// Indices of a conversation within the workspace.
#[derive(Clone, Copy, PartialEq)]
struct Selection {
    project: usize,
    conversation: usize,
}

/// What a sidebar context menu acts on. Held by identity rather than index,
/// because sending a prompt reorders conversations while the menu or its
/// confirmation is open.
#[derive(Clone)]
enum MenuTarget {
    Project(PathBuf),
    /// A conversation, known by its prompt entity.
    Conversation(Entity<TextArea>),
    /// The conversation's selected text; the menu offers Copy.
    Text,
}

struct ContextMenu {
    target: MenuTarget,
    position: Point<Pixels>,
}

/// A conversation's current model as the store writes it.
pub(crate) fn stored_agent(model: &AgentModel) -> StoredAgent {
    match model {
        AgentModel::Claude { model, thinking } => StoredAgent::Claude {
            model: model.clone(),
            thinking: *thinking,
        },
        AgentModel::Pi {
            provider,
            model,
            thinking,
        } => StoredAgent::Pi {
            provider: provider.to_string(),
            model: model.to_string(),
            thinking: *thinking,
        },
        AgentModel::Antigravity { model, thinking } => StoredAgent::Antigravity {
            model: model.to_string(),
            thinking: *thinking,
        },
    }
}

/// A stored agent selection as the workspace's runtime model.
pub(crate) fn agent_model_from_stored(stored: StoredAgent) -> AgentModel {
    match stored {
        StoredAgent::Claude { model, thinking } => AgentModel::Claude { model, thinking },
        StoredAgent::Pi {
            provider,
            model,
            thinking,
        } => AgentModel::Pi {
            provider: provider.into(),
            model: model.into(),
            thinking,
        },
        StoredAgent::Antigravity { model, thinking } => AgentModel::Antigravity {
            model: model.into(),
            thinking,
        },
    }
}

/// The file picker opened by an `@` mention, while it is open.
#[derive(Clone)]
struct MentionState {
    /// The prompt whose text holds the mention query.
    prompt: Entity<TextArea>,
    /// The `@` that opened the picker, and the caret when it did: the
    /// span a pick replaces with the chosen file's path.
    at: usize,
    end: usize,
    /// The query typed after the `@`, kept in the prompt's text.
    query: String,
    /// The folder the picker lists files from.
    root: PathBuf,
}

pub struct Workspace {
    /// The database every project, conversation and message is written to.
    store: Store,
    /// The settings new conversations start with, edited in the settings
    /// window.
    pub(crate) defaults: Defaults,
    projects: Vec<Project>,
    selected: Option<Selection>,
    /// The worktree source dropdown of the selected conversation, when
    /// open.
    worktree_menu: WorktreeMenu,
    /// pi's model catalog, filled lazily when a conversation picks pi.
    pi_models: PiModelsState,
    /// Antigravity's model catalog, filled lazily the same way.
    agy_models: AntigravityModelsState,
    /// What the sidebar footer's update control is doing or showing.
    update: UpdateState,
    /// Whether this build can update itself at all; a `cargo run` build
    /// outside any app bundle hides the footer.
    can_update: bool,
    /// Whether the model picker modal is open.
    modal_open: bool,
    /// The provider rail the modal shows.
    modal_rail: usize,
    /// The keyboard-highlighted row of the modal's model list.
    modal_highlight: usize,
    modal_scroll: ScrollHandle,
    modal_scrollbar: ScrollbarState,
    /// The modal's search field, shared across conversations.
    search: Entity<SearchField>,
    /// The file picker opened by an `@` mention, while it is open.
    mention: Option<MentionState>,
    /// The keyboard-highlighted row of the picker's list.
    mention_highlight: usize,
    mention_scroll: ScrollHandle,
    mention_scrollbar: ScrollbarState,
    /// Folder listings already fetched, keyed by folder, so reopening
    /// the picker is instant.
    mention_cache: HashMap<PathBuf, Vec<String>>,
    /// The folder listing being fetched, if one is.
    mention_listing: Option<PathBuf>,
    /// The `@` whose picker the user dismissed, so typing on in the same
    /// token does not immediately reopen it.
    mention_dismissed: Option<(EntityId, usize)>,
    /// The sidebar's right-click menu, while open.
    context_menu: Option<ContextMenu>,
    /// The conversation's text selection, shared with the selectable text
    /// blocks the conversation renders.
    text_store: TextSelectionStore,
    /// The last render's selectable blocks, by document-order ordinal —
    /// what a selection's endpoints resolve against when copying.
    text_registry: Vec<SharedString>,
}

impl Workspace {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let store = Store::open();
        let defaults = Defaults::from_stored(&store.load_defaults());
        let projects = Self::load_projects(&store, &defaults, cx);
        // The most recently added project opens selected, with its first
        // conversation; a store with nothing in it simply starts empty.
        let selected = (!projects.is_empty()).then_some(Selection {
            project: 0,
            conversation: 0,
        });
        let workspace = Self {
            store,
            defaults,
            projects,
            selected,
            worktree_menu: WorktreeMenu::Closed,
            pi_models: PiModelsState::NotLoaded,
            agy_models: AntigravityModelsState::NotLoaded,
            update: UpdateState::Idle,
            can_update: updater::install_target().is_some(),
            modal_open: false,
            modal_rail: 0,
            modal_highlight: 0,
            modal_scroll: ScrollHandle::new(),
            modal_scrollbar: ScrollbarState::default(),
            search: cx.new(SearchField::new),
            mention: None,
            mention_highlight: 0,
            mention_scroll: ScrollHandle::new(),
            mention_scrollbar: ScrollbarState::default(),
            mention_cache: HashMap::new(),
            mention_listing: None,
            mention_dismissed: None,
            context_menu: None,
            text_store: Default::default(),
            text_registry: Vec::new(),
        };
        if let Some(conversation) = workspace.selected_conversation() {
            conversation.scroll_handle.scroll_to_bottom();
        }
        for project in &workspace.projects {
            for conversation in &project.conversations {
                Self::watch_prompt(&conversation.prompt, window, cx);
            }
        }
        // Re-render the modal's model list whenever the query changes.
        cx.observe(&workspace.search.clone(), |_, _, cx| cx.notify())
            .detach();
        workspace
    }

    fn watch_prompt(prompt: &Entity<TextArea>, window: &mut Window, cx: &mut Context<Self>) {
        cx.subscribe_in(prompt, window, Self::send).detach();
        cx.subscribe_in(prompt, window, Self::on_selector_toggled)
            .detach();
        cx.subscribe_in(prompt, window, Self::on_mention_trigger)
            .detach();
        cx.subscribe_in(prompt, window, Self::on_mention_key)
            .detach();
    }

    /// Rebuilds projects, conversations and message history from the store.
    /// An empty or disabled store yields no projects; the user opens one.
    fn load_projects(store: &Store, defaults: &Defaults, cx: &mut App) -> Vec<Project> {
        store
            .load_projects()
            .into_iter()
            .map(|stored_project| {
                let conversations = stored_project
                    .conversations
                    .iter()
                    .map(|stored| {
                        let model = agent_model_from_stored(stored.agent.clone());
                        let messages = stored
                            .messages
                            .iter()
                            .map(|message| Message {
                                role: match message.role {
                                    StoredRole::User => Role::User,
                                    StoredRole::Assistant => Role::Assistant,
                                },
                                kind: message.kind.into(),
                                text: SharedString::from(message.text.clone()),
                            })
                            .collect();
                        let mut conversation =
                            Conversation::new(stored.title.clone(), messages, model, cx);
                        conversation.db_id = stored.id;
                        conversation.agent_session_id = stored.agent_session_id.clone();
                        conversation.permissions = stored.permissions;
                        // A reloaded conversation kept no snapshot of the
                        // prefix it was created under, so the current
                        // default stands in for it.
                        conversation.branch_prefix = defaults.branch_prefix.clone();
                        if let Some(stored_worktree) = &stored.worktree {
                            conversation = conversation
                                .in_worktree(
                                    stored_worktree.path.clone(),
                                    stored_worktree.branch.clone(),
                                    WorktreeSource::from_stored(&stored_worktree.source),
                                )
                                .with_worktree();
                        }
                        conversation
                    })
                    .collect();
                let mut project =
                    Project::new(stored_project.id, stored_project.path, conversations);
                project.expanded = stored_project.expanded;
                project
            })
            .collect()
    }

    /// Sends the prompt's text as the next message of its conversation.
    fn send(
        &mut self,
        prompt: &Entity<TextArea>,
        _: &Submitted,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some((project_ix, project)) = self
            .projects
            .iter_mut()
            .enumerate()
            .find(|(_, project)| project.conversations.iter().any(|c| &c.prompt == prompt))
        else {
            return;
        };
        let Some(ix) = project
            .conversations
            .iter()
            .position(|c| &c.prompt == prompt)
        else {
            return;
        };
        let text = prompt.update(cx, |prompt, cx| prompt.take_text(window, cx));
        let text = text.trim();
        if text.is_empty() {
            return;
        }

        let mut conversation = project.conversations.remove(ix);
        if conversation.messages.is_empty() {
            conversation.title = title_from(text);
            self.store
                .rename_conversation(conversation.db_id, &conversation.title);
            let (provider, name, thinking) = selector_info(&conversation.model);
            prompt.update(cx, |prompt, cx| {
                prompt.set_max_height_fraction(PROMPT_MAX_HEIGHT_WITH_CONVERSATION, cx);
                // The conversation has started: its model is now fixed.
                prompt.set_selector_info(provider, name, thinking, false, cx);
            });
            self.modal_open = false;
        }
        conversation.messages.push(Message {
            role: Role::User,
            kind: BlockKind::Text,
            text: text.to_string().into(),
        });
        self.store.insert_message(
            conversation.db_id,
            StoredRole::User,
            StoredMessageKind::Text,
            text,
        );
        conversation.scroll_handle.scroll_to_bottom();

        // The conversation's agent session starts with its first prompt and
        // lives on for the later ones.
        let mut backend = conversation.agent.clone();
        let mut stream = None;
        if backend.is_none()
            && conversation.worktree
            && matches!(conversation.workdir, Workdir::Project)
        {
            // The conversation wants a worktree but has none yet: this
            // first prompt checks one out, and the prompt — plus any that
            // arrive while `git worktree add` runs — waits for it to
            // settle before the session starts. A conversation that
            // already has a worktree, stored or fresh, skips this and
            // starts straight in it.
            conversation.queued_prompts.push(text.to_string());
            if !conversation.worktree_creating {
                let branch = worktree_branch(&conversation.branch_prefix);
                let path = worktree_path(project, &branch);
                conversation.worktree_creating = true;
                let start = WorktreeStart {
                    db_id: conversation.db_id,
                    path,
                    branch,
                    source: conversation.worktree_source.clone(),
                    project_path: project.path.clone(),
                };
                let prompt = conversation.prompt.clone();
                let (run_path, run_branch, run_source, run_project) = (
                    start.path.clone(),
                    start.branch.clone(),
                    start.source.clone(),
                    start.project_path.clone(),
                );
                cx.spawn_in(window, async move |workspace, cx| {
                    let (result_tx, mut result_rx) = mpsc::unbounded_channel();
                    std::thread::spawn(move || {
                        let result = (|| -> Result<(), String> {
                            // The cut ref comes from the local copy, so
                            // refresh it first — the worktree should start
                            // on current code, not whatever was last
                            // fetched. "Current checkout" is the folder's
                            // live state, which a fetch cannot change.
                            let from = match &run_source {
                                WorktreeSource::Origin => {
                                    git::fetch_origin(&run_project)?;
                                    git::default_branch(&run_project)?
                                }
                                WorktreeSource::Checkout => "HEAD".to_string(),
                                WorktreeSource::Branch(name) => {
                                    git::fetch_origin(&run_project)?;
                                    git::sync_branch(&run_project, name)?
                                }
                            };
                            git::add_worktree(&run_project, &run_path, &run_branch, &from)
                        })();
                        let _ = result_tx.send(result);
                    });
                    let result = result_rx.recv().await;
                    workspace
                        .update_in(cx, |workspace, window, cx| {
                            workspace.finish_worktree_start(prompt, start, result, window, cx)
                        })
                        .ok();
                })
                .detach();
            }
        } else if backend.is_none() {
            // The CLI keeps its own transcript of every session under an
            // id, so a conversation continues where it left off after a
            // restart: a stored id resumes that session, and a fresh
            // conversation gets a new id recorded for its later restarts.
            // Antigravity is the exception — it assigns its own session id,
            // so nothing is pinned here: a stored id is what its start
            // resumes, and the new one arrives through its event stream to
            // be stored.
            let (session_id, resume) = match conversation.agent_kind {
                AgentKind::Antigravity => (Uuid::new_v4(), conversation.agent_session_id.is_some()),
                _ => {
                    let (session_id, resume) = conversation
                        .agent_session_id
                        .as_deref()
                        .and_then(|id| Uuid::parse_str(id).ok().map(|id| (id, true)))
                        .unwrap_or_else(|| (Uuid::new_v4(), false));
                    let session_id_text = session_id.to_string();
                    conversation.agent_session_id = Some(session_id_text.clone());
                    self.store
                        .set_conversation_agent_session(conversation.db_id, &session_id_text);
                    (session_id, resume)
                }
            };
            let (started, rx) =
                Self::start_agent(&mut conversation, &project.path, session_id, resume);
            backend = Some(started);
            stream = Some(rx);
        }

        // The most recently active conversation moves to the top.
        project.conversations.insert(0, conversation);
        if let Some(selected) = &mut self.selected
            && selected.project == project_ix
        {
            if selected.conversation == ix {
                selected.conversation = 0;
            } else if selected.conversation < ix {
                selected.conversation += 1;
            }
        }
        cx.notify();

        if let (Some(stream), Some(backend)) = (stream, backend.as_ref()) {
            self.watch_agent(backend.id(), stream, window, cx);
        }
        if let Some(backend) = backend {
            backend.send(text);
        }
    }

    /// Folds a conversation's agent events into its messages until the
    /// conversation — and the CLI process behind it — goes away.
    fn watch_agent(
        &mut self,
        session_id: usize,
        mut stream: AgentStream,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.spawn_in(window, async move |workspace, cx| {
            while let Some(event) = stream.recv().await {
                if workspace
                    .update(cx, |workspace, cx| {
                        workspace.apply_agent_event(session_id, event, cx)
                    })
                    .is_err()
                {
                    return;
                }
            }
        })
        .detach();
    }

    fn apply_agent_event(&mut self, session_id: usize, event: AgentEvent, cx: &mut Context<Self>) {
        // Each backend's sessions number independently, so the event's
        // backend disambiguates the conversation that owns it.
        let kind = match &event {
            AgentEvent::Claude(_) => AgentKind::Claude,
            AgentEvent::Pi(_) => AgentKind::Pi,
            AgentEvent::Antigravity(_) => AgentKind::Antigravity,
        };
        let Some(conversation) = self
            .projects
            .iter_mut()
            .flat_map(|project| project.conversations.iter_mut())
            .find(|conversation| {
                conversation
                    .agent
                    .as_ref()
                    .is_some_and(|backend| backend.id() == session_id && backend.kind() == kind)
            })
        else {
            return;
        };
        match event {
            AgentEvent::Claude(ClaudeEvent::TurnStart)
            | AgentEvent::Pi(PiEvent::TurnStart)
            | AgentEvent::Antigravity(AntigravityEvent::TurnStart) => {
                Self::finalize_blocks(conversation, &self.store);
                conversation.blocks = Some(Vec::new());
            }
            AgentEvent::Claude(ClaudeEvent::Delta(text))
            | AgentEvent::Pi(PiEvent::Delta(text))
            | AgentEvent::Antigravity(AntigravityEvent::Delta(text)) => {
                conversation.push_stream(BlockKind::Text, &text);
                conversation.autoscroll_to_end();
            }
            AgentEvent::Claude(ClaudeEvent::Thinking(text))
            | AgentEvent::Pi(PiEvent::Thinking(text)) => {
                conversation.push_stream(BlockKind::Thinking, &text);
                conversation.autoscroll_to_end();
            }
            AgentEvent::Claude(ClaudeEvent::Tool { id, name, detail })
            | AgentEvent::Pi(PiEvent::Tool { id, name, detail })
            | AgentEvent::Antigravity(AntigravityEvent::Tool { id, name, detail }) => {
                conversation.push_tool(id, name, detail);
                conversation.autoscroll_to_end();
            }
            AgentEvent::Claude(ClaudeEvent::ToolResult { id, text, is_error })
            | AgentEvent::Pi(PiEvent::ToolResult { id, text, is_error })
            | AgentEvent::Antigravity(AntigravityEvent::ToolResult { id, text, is_error }) => {
                conversation.apply_tool_result(id, text, is_error);
                conversation.autoscroll_to_end();
            }
            AgentEvent::Claude(ClaudeEvent::Model(model)) => {
                conversation.reported_model = Some(model.into());
            }
            // Antigravity assigns its own session id; store it so a later
            // start resumes the conversation's own history.
            AgentEvent::Antigravity(AntigravityEvent::Session(id)) => {
                conversation.agent_session_id = Some(id.clone());
                self.store
                    .set_conversation_agent_session(conversation.db_id, &id);
            }
            AgentEvent::Claude(ClaudeEvent::Approval(request))
            | AgentEvent::Pi(PiEvent::Approval(request))
            | AgentEvent::Antigravity(AntigravityEvent::Approval(request)) => {
                conversation.approvals.push(request);
                conversation.autoscroll_to_end();
            }
            AgentEvent::Claude(ClaudeEvent::Question(request))
            | AgentEvent::Pi(PiEvent::Question(request)) => {
                conversation.questions.push(request);
                Self::refresh_question_state(conversation, cx);
                conversation.autoscroll_to_end();
            }
            AgentEvent::Claude(ClaudeEvent::TurnDone)
            | AgentEvent::Pi(PiEvent::TurnDone)
            | AgentEvent::Antigravity(AntigravityEvent::TurnDone) => {
                Self::finalize_blocks(conversation, &self.store);
                conversation.blocks = None;
                conversation.approvals.clear();
                conversation.questions.clear();
                conversation.question_state = None;
                conversation.autoscroll_to_end();
            }
            AgentEvent::Claude(ClaudeEvent::Failed(message))
            | AgentEvent::Pi(PiEvent::Failed(message))
            | AgentEvent::Antigravity(AntigravityEvent::Failed(message)) => {
                Self::finalize_blocks(conversation, &self.store);
                conversation.blocks = None;
                conversation.approvals.clear();
                conversation.questions.clear();
                conversation.question_state = None;
                let text = format!("⚠️ {message}");
                conversation.messages.push(Message {
                    role: Role::Assistant,
                    kind: BlockKind::Text,
                    text: text.clone().into(),
                });
                self.store.insert_message(
                    conversation.db_id,
                    StoredRole::Assistant,
                    StoredMessageKind::Text,
                    &text,
                );
                conversation.autoscroll_to_end();
            }
        }
        cx.notify();
    }

    /// Moves the turn in progress into the conversation's history, one
    /// stored block per piece, so the order the agent produced them in
    /// survives a restart. Blocks that streamed nothing are dropped.
    fn finalize_blocks(conversation: &mut Conversation, store: &Store) {
        let Some(blocks) = conversation.blocks.take() else {
            return;
        };
        for block in blocks {
            if block.text.trim().is_empty() {
                continue;
            }
            store.insert_message(
                conversation.db_id,
                StoredRole::Assistant,
                block.kind.into(),
                &block.text,
            );
            conversation.messages.push(Message {
                role: Role::Assistant,
                kind: block.kind,
                text: block.text.into(),
            });
        }
    }

    fn conversation(&self, selection: Selection) -> Option<&Conversation> {
        self.projects
            .get(selection.project)?
            .conversations
            .get(selection.conversation)
    }

    fn selected_conversation(&self) -> Option<&Conversation> {
        self.selected
            .and_then(|selection| self.conversation(selection))
    }

    /// Shows the conversation and moves typing focus to its prompt.
    fn select(&mut self, selection: Selection, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conversation) = self.conversation(selection) else {
            return;
        };
        if self.selected != Some(selection) {
            // Conversations open at their most recent message.
            conversation.scroll_handle.scroll_to_bottom();
            self.selected = Some(selection);
            // The picker configures one conversation; switching away closes
            // it and the worktree source dropdown with it. The prompt keeps
            // its own "picker open" flag, so reset it or its navigation keys
            // stay captured when this conversation is opened again.
            self.modal_open = false;
            if let Some(mention) = self.mention.take() {
                let prompt = mention.prompt;
                prompt.update(cx, |prompt, cx| prompt.set_mention_open(false, cx));
            }
            self.mention_dismissed = None;
            self.worktree_menu = WorktreeMenu::Closed;
            // A selection belongs to the conversation it was made in.
            self.text_store.clear();
            cx.notify();
        }
        if let Some(focus) = self.prompt_focus_handle(cx) {
            window.focus(&focus, cx);
        }
    }

    /// The selected conversation's prompt.
    pub fn prompt_focus_handle(&self, cx: &App) -> Option<FocusHandle> {
        self.selected_conversation()
            .map(|conversation| conversation.prompt.focus_handle(cx))
    }

    /// Asks GitHub for a release newer than this build. The blocking HTTP
    /// call runs on a dedicated thread — the main thread must never wait on
    /// the network — and reports back over a channel, the same shape the
    /// agent sessions use: this task awaits the channel with `recv().await`,
    /// which yields at await points instead of blocking.
    fn check_for_updates(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A check already running — or an install in flight — owns the
        // footer; further clicks are ignored until it settles.
        if matches!(
            self.update,
            UpdateState::Checking | UpdateState::Downloading { .. }
        ) {
            return;
        }
        self.update = UpdateState::Checking;
        cx.notify();

        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        std::thread::spawn(move || {
            let _ = events_tx.send(UpdateEvent::Checked(updater::check_latest()));
        });
        cx.spawn_in(window, async move |this, cx| {
            while let Some(UpdateEvent::Checked(result)) = events_rx.recv().await {
                let _ = this.update(cx, |this, cx| {
                    this.update = match result {
                        Ok(None) => UpdateState::UpToDate,
                        Ok(Some(release)) => UpdateState::Available { release },
                        Err(message) => UpdateState::Failed {
                            message,
                            release: None,
                        },
                    };
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Downloads and installs the pending release, then restarts the app
    /// onto it. Like the check, the blocking work runs on a dedicated
    /// thread; download progress and any failure stream back over the
    /// channel. A successful install replaces the process before the
    /// channel's last event can even be delivered.
    fn install_update(
        &mut self,
        release: ReleaseInfo,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if matches!(self.update, UpdateState::Downloading { .. }) {
            return;
        }
        self.update = UpdateState::Downloading {
            release: release.clone(),
            percent: None,
        };
        cx.notify();

        let (events_tx, mut events_rx) = mpsc::unbounded_channel();
        let for_thread = release.clone();
        std::thread::spawn(move || updater::install(&for_thread, events_tx));
        cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = events_rx.recv().await {
                let _ = this.update(cx, |this, cx| match event {
                    UpdateEvent::Progress(percent) => {
                        if let UpdateState::Downloading { percent: shown, .. } = &mut this.update {
                            *shown = Some(percent);
                        }
                        cx.notify();
                    }
                    UpdateEvent::Done(message) => {
                        this.update = UpdateState::Failed {
                            message,
                            release: Some(release.clone()),
                        };
                        cx.notify();
                    }
                    UpdateEvent::Checked(_) => {}
                });
            }
        })
        .detach();
    }

    /// Asks for a folder and opens it as a project.
    fn open_project(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open Project".into()),
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            this.update_in(cx, |this, window, cx| this.add_project(path, window, cx))
                .ok();
        })
        .detach();
    }

    /// Opens the settings window, or brings the open one to the front —
    /// one settings window at a time.
    pub(crate) fn open_settings(&mut self, cx: &mut Context<Self>) {
        if let Some(handle) = cx
            .windows()
            .into_iter()
            .find_map(|handle| handle.downcast::<SettingsView>())
        {
            let _ = handle.update(cx, |_, window, _| window.activate_window());
            return;
        }
        let workspace = cx.entity();
        let bounds = Bounds::centered(None, size(px(560.), px(640.)), cx);
        cx.open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("Settings".into()),
                    ..Default::default()
                }),
                ..Default::default()
            },
            move |window, cx| cx.new(|cx| SettingsView::new(workspace.clone(), window, cx)),
        )
        .detach_and_log_err(cx);
    }

    fn add_project(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        // A folder that is already open just gets focused.
        if let Some(ix) = self
            .projects
            .iter()
            .position(|project| project.path == path)
        {
            let project = &mut self.projects[ix];
            project.expanded = true;
            self.store.set_project_expanded(project.db_id, true);
            if project.conversations.is_empty() {
                self.create_conversation(ix, window, cx);
            } else {
                let conversation = match self.selected {
                    Some(selected) if selected.project == ix => selected.conversation,
                    _ => 0,
                };
                self.select(
                    Selection {
                        project: ix,
                        conversation,
                    },
                    window,
                    cx,
                );
            }
            return;
        }

        let db_id = self.store.insert_project(&path).unwrap_or(0);
        let mut conversation = Conversation::untitled(&self.defaults, cx);
        conversation.db_id = self
            .store
            .insert_conversation(
                db_id,
                "New conversation",
                &stored_agent(&conversation.model),
            )
            .unwrap_or(0);
        Self::watch_prompt(&conversation.prompt, window, cx);
        self.projects
            .insert(0, Project::new(db_id, path, vec![conversation]));
        if let Some(selected) = &mut self.selected {
            selected.project += 1;
        }
        self.select(
            Selection {
                project: 0,
                conversation: 0,
            },
            window,
            cx,
        );
    }

    fn create_conversation(&mut self, project: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(target) = self.projects.get(project) else {
            return;
        };
        let project_id = target.db_id;
        let mut conversation = Conversation::untitled(&self.defaults, cx);
        conversation.db_id = self
            .store
            .insert_conversation(
                project_id,
                "New conversation",
                &stored_agent(&conversation.model),
            )
            .unwrap_or(0);
        Self::watch_prompt(&conversation.prompt, window, cx);
        let Some(target) = self.projects.get_mut(project) else {
            return;
        };
        target.conversations.insert(0, conversation);
        target.expanded = true;
        if let Some(selected) = &mut self.selected
            && selected.project == project
        {
            selected.conversation += 1;
        }
        self.select(
            Selection {
                project,
                conversation: 0,
            },
            window,
            cx,
        );
    }

    /// Moves a conversation that hasn't started yet between the project
    /// folder and a worktree. The choice is only pending until the first
    /// prompt — that is when `git worktree add` runs — so switching away
    /// before then just clears it.
    fn set_worktree(&mut self, selection: Selection, worktree: bool, cx: &mut Context<Self>) {
        let Some(conversation) = self.conversation(selection) else {
            return;
        };
        if !conversation.messages.is_empty()
            || conversation.worktree_creating
            || worktree == conversation.worktree
        {
            return;
        }
        let db_id = conversation.db_id;
        self.worktree_menu = WorktreeMenu::Closed;
        let conversation =
            &mut self.projects[selection.project].conversations[selection.conversation];
        conversation.worktree = worktree;
        if !worktree {
            // A worktree stored by an earlier run goes with the choice;
            // this conversation has no worktree of its own yet.
            conversation.workdir = Workdir::Project;
            self.store.set_conversation_worktree(db_id, None);
        }
        cx.notify();
    }

    /// Starts the conversation's agent session in `project_path` under
    /// `session_id`: resuming restores the transcript the CLI persisted
    /// for that id, and a fresh start pins the id for later resumes.
    /// Returns the backend paired with its event stream.
    fn start_agent(
        conversation: &mut Conversation,
        project_path: &Path,
        session_id: Uuid,
        resume: bool,
    ) -> (Backend, AgentStream) {
        let path = conversation.path(project_path).to_path_buf();
        let (started, rx) = match conversation.agent_kind {
            AgentKind::Claude => {
                let model = match &conversation.model {
                    AgentModel::Claude { model, .. } => model.clone(),
                    _ => ClaudeModel::Sonnet,
                };
                let (session, rx) = ClaudeSession::start(
                    &path,
                    model,
                    claude_effort(conversation.model.thinking()),
                    session_id,
                    resume,
                    conversation.permissions,
                );
                (Backend::Claude(session), AgentStream::Claude(rx))
            }
            AgentKind::Pi => {
                let (provider, model, thinking) = match &conversation.model {
                    AgentModel::Pi {
                        provider,
                        model,
                        thinking,
                    } => (Some(provider.clone()), Some(model.clone()), *thinking),
                    _ => (None, None, ThinkingEffort::Off),
                };
                let (session, rx) = PiSession::start(
                    &path,
                    provider.as_ref().map(SharedString::as_str),
                    model.as_ref().map(SharedString::as_str),
                    pi_thinking_level(thinking),
                    &session_id.to_string(),
                    conversation.permissions,
                );
                (Backend::Pi(session), AgentStream::Pi(rx))
            }
            AgentKind::Antigravity => {
                // Antigravity assigns its own session id: the stored one,
                // when there is one, is what the start resumes; `session_id`
                // and `resume` above are Claude's and pi's business.
                let model = match &conversation.model {
                    AgentModel::Antigravity { model, .. } => Some(model.clone()),
                    _ => None,
                };
                let (session, rx) = AntigravitySession::start(
                    &path,
                    model.as_ref().map(SharedString::as_str),
                    agy_thinking_level(conversation.model.thinking()),
                    conversation.agent_session_id.as_deref(),
                    conversation.permissions,
                );
                (Backend::Antigravity(session), AgentStream::Antigravity(rx))
            }
        };
        conversation.agent = Some(started.clone());
        (started, rx)
    }

    /// Starts the session a worktree-pending conversation's first prompt
    /// waited for. A successful check-out becomes the workdir and the
    /// session starts there; a failure is an in-conversation note and no
    /// session starts — the prompts that waited keep waiting for the
    /// next attempt, in order.
    fn finish_worktree_start(
        &mut self,
        prompt: Entity<TextArea>,
        start: WorktreeStart,
        result: Option<Result<(), String>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(conversation) = self
            .projects
            .iter_mut()
            .flat_map(|project| project.conversations.iter_mut())
            .find(|conversation| conversation.prompt == prompt)
        else {
            // The conversation went away while git ran; nothing claims
            // the check-out, so it is removed again and only a failure is
            // worth a log line.
            if result.as_ref().is_some_and(Result::is_ok) {
                let (project_path, path, branch) = (
                    start.project_path.clone(),
                    start.path.clone(),
                    start.branch.clone(),
                );
                std::thread::spawn(move || {
                    if let Err(err) = git::remove_worktree(&project_path, &path, &branch) {
                        eprintln!("worktree: could not remove {}: {err}", path.display());
                    }
                });
            }
            return;
        };
        conversation.worktree_creating = false;
        match result {
            Some(Ok(())) => {
                let stored_source = start.source.to_stored();
                conversation.workdir = Workdir::Worktree {
                    path: start.path.clone(),
                    branch: start.branch.clone().into(),
                    source: start.source,
                };
                self.store.set_conversation_worktree(
                    start.db_id,
                    Some(StoredWorktree {
                        path: start.path,
                        branch: start.branch,
                        source: stored_source,
                    }),
                );
            }
            other => {
                let err = match other {
                    Some(Err(err)) => err,
                    _ => "git did not finish".to_string(),
                };
                let text = format!("⚠️ Could not create worktree: {err}");
                conversation.messages.push(Message {
                    role: Role::Assistant,
                    kind: BlockKind::Text,
                    text: text.clone().into(),
                });
                self.store.insert_message(
                    start.db_id,
                    StoredRole::Assistant,
                    StoredMessageKind::Text,
                    &text,
                );
                conversation.scroll_handle.scroll_to_bottom();
                cx.notify();
                return;
            }
        }
        // The session starts in the worktree that now exists, and every
        // prompt that waited for it is sent in order.
        let prompts = std::mem::take(&mut conversation.queued_prompts);
        let (session_id, resume) = match conversation.agent_kind {
            AgentKind::Antigravity => (Uuid::new_v4(), conversation.agent_session_id.is_some()),
            _ => {
                let (session_id, resume) = conversation
                    .agent_session_id
                    .as_deref()
                    .and_then(|id| Uuid::parse_str(id).ok().map(|id| (id, true)))
                    .unwrap_or_else(|| (Uuid::new_v4(), false));
                let session_id_text = session_id.to_string();
                conversation.agent_session_id = Some(session_id_text.clone());
                self.store
                    .set_conversation_agent_session(start.db_id, &session_id_text);
                (session_id, resume)
            }
        };
        let (backend, stream) =
            Self::start_agent(conversation, &start.project_path, session_id, resume);
        cx.notify();
        self.watch_agent(backend.id(), stream, window, cx);
        for text in &prompts {
            backend.send(text);
        }
    }

    /// Remembers where the next worktree will branch off. The choice
    /// sticks until a worktree exists; a created worktree's source is
    /// fixed.
    fn set_worktree_source(
        &mut self,
        selection: Selection,
        source: WorktreeSource,
        cx: &mut Context<Self>,
    ) {
        let Some(conversation) = self
            .projects
            .get(selection.project)
            .and_then(|project| project.conversations.get(selection.conversation))
        else {
            return;
        };
        if matches!(conversation.workdir, Workdir::Worktree { .. })
            || conversation.worktree_creating
        {
            return;
        }
        let conversation =
            &mut self.projects[selection.project].conversations[selection.conversation];
        conversation.worktree_source = source;
        self.worktree_menu = WorktreeMenu::Closed;
        cx.notify();
    }

    /// Opens or closes the worktree source dropdown. Opening it fetches
    /// the project's branches for the list; only a pending choice opens
    /// it — a created worktree's source is fixed.
    fn toggle_worktree_menu(
        &mut self,
        selection: Selection,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(self.worktree_menu, WorktreeMenu::Closed) {
            self.worktree_menu = WorktreeMenu::Closed;
            cx.notify();
            return;
        }
        let Some(conversation) = self.conversation(selection) else {
            return;
        };
        if matches!(conversation.workdir, Workdir::Worktree { .. })
            || conversation.worktree_creating
        {
            return;
        }
        let Some(project_path) = self
            .projects
            .get(selection.project)
            .map(|project| project.path.clone())
        else {
            return;
        };
        self.worktree_menu = WorktreeMenu::Loading(project_path.clone());
        cx.notify();

        let (result_tx, mut result_rx) = mpsc::unbounded_channel();
        let expected = project_path.clone();
        std::thread::spawn(move || {
            let _ = result_tx.send(git::branches(&project_path));
        });
        cx.spawn_in(window, async move |workspace, cx| {
            let result = result_rx.recv().await;
            workspace
                .update(cx, |workspace, cx| {
                    // The dropdown may have closed, or another project
                    // opened, while the fetch ran; a stale result is
                    // dropped.
                    let still_open = matches!(
                        &workspace.worktree_menu,
                        WorktreeMenu::Loading(path) if *path == expected
                    );
                    if !still_open {
                        return;
                    }
                    workspace.worktree_menu = match result {
                        Some(Ok(branches)) => WorktreeMenu::Open(branches),
                        Some(Err(err)) => WorktreeMenu::Failed(err),
                        None => WorktreeMenu::Failed("git did not finish".to_string()),
                    };
                    cx.notify();
                })
                .ok();
        })
        .detach();
    }

    /// Changes what a conversation's agent may do unasked. A running
    /// session hears about it too, and applies it from the next prompt on.
    fn set_permissions(
        &mut self,
        selection: Selection,
        permissions: Permissions,
        cx: &mut Context<Self>,
    ) {
        let Some(conversation) = self
            .projects
            .get_mut(selection.project)
            .and_then(|project| project.conversations.get_mut(selection.conversation))
        else {
            return;
        };
        if conversation.permissions == permissions {
            return;
        }
        conversation.permissions = permissions;
        if let Some(agent) = &conversation.agent {
            agent.set_permissions(permissions);
        }
        self.store
            .set_conversation_permissions(conversation.db_id, permissions);
        cx.notify();
    }

    /// Applies a change to the settings new conversations start with and
    /// remembers it, the way every other setting here applies at once.
    pub(crate) fn change_defaults(
        &mut self,
        change: impl FnOnce(&mut Defaults),
        cx: &mut Context<Self>,
    ) {
        change(&mut self.defaults);
        self.store.save_defaults(&self.defaults.to_stored());
        cx.notify();
    }

    /// Passes the user's verdict on a pending tool call to the agent.
    fn answer_approval(
        &mut self,
        selection: Selection,
        id: &str,
        allow: bool,
        cx: &mut Context<Self>,
    ) {
        let Some(conversation) = self
            .projects
            .get_mut(selection.project)
            .and_then(|project| project.conversations.get_mut(selection.conversation))
        else {
            return;
        };
        let Some(ix) = conversation.approvals.iter().position(|a| a.id == id) else {
            return;
        };
        conversation.approvals.remove(ix);
        if let Some(agent) = &conversation.agent {
            agent.answer(id, allow);
        }
        cx.notify();
    }

    /// Passes the user's answers to the pending question the card shows.
    /// Does nothing while any of its questions is still unanswered.
    fn answer_question(&mut self, selection: Selection, id: &str, cx: &mut Context<Self>) {
        let Some(conversation) = self
            .projects
            .get_mut(selection.project)
            .and_then(|project| project.conversations.get_mut(selection.conversation))
        else {
            return;
        };
        // Only the oldest pending question has a card and a draft.
        if conversation.questions.first().map(|q| q.id.as_str()) != Some(id) {
            return;
        }
        // The draft comes out of the conversation so its text fields can
        // be read without a borrow of the conversation living on while the
        // queue below is updated.
        let request = conversation.questions[0].clone();
        let draft = conversation.question_state.take();
        let mut answers = Vec::with_capacity(request.questions.len());
        let mut complete = draft.is_some();
        if let Some(draft) = draft.as_ref() {
            for index in 0..request.questions.len() {
                let text = draft
                    .fields
                    .get(index)
                    .map(|field| field.read(cx).value().trim().to_string())
                    .unwrap_or_default();
                let answer = if !text.is_empty() {
                    text
                } else {
                    draft
                        .picks
                        .get(index)
                        .map_or(String::new(), |picks| picks.join(", "))
                };
                if answer.is_empty() {
                    complete = false;
                    break;
                }
                answers.push(answer);
            }
        }
        if !complete {
            conversation.question_state = draft;
            return;
        }
        conversation.questions.remove(0);
        Self::refresh_question_state(conversation, cx);
        if let Some(agent) = &conversation.agent {
            agent.answer_question(id, answers);
        }
        cx.notify();
    }

    /// Passes the user's skip of the pending question the card shows; the
    /// agent sees the skip as the question's answer.
    fn skip_question(&mut self, selection: Selection, id: &str, cx: &mut Context<Self>) {
        let Some(conversation) = self
            .projects
            .get_mut(selection.project)
            .and_then(|project| project.conversations.get_mut(selection.conversation))
        else {
            return;
        };
        if conversation.questions.first().map(|q| q.id.as_str()) != Some(id) {
            return;
        }
        conversation.questions.remove(0);
        Self::refresh_question_state(conversation, cx);
        if let Some(agent) = &conversation.agent {
            agent.skip_question(id);
        }
        cx.notify();
    }

    /// Picks or unpicks one of a pending question's options; picking clears
    /// the question's typed text, so the last action is the answer.
    fn toggle_question_option(
        &mut self,
        selection: Selection,
        id: &str,
        question: usize,
        label: String,
        cx: &mut Context<Self>,
    ) {
        let Some(conversation) = self
            .projects
            .get_mut(selection.project)
            .and_then(|project| project.conversations.get_mut(selection.conversation))
        else {
            return;
        };
        if conversation.questions.first().map(|q| q.id.as_str()) != Some(id) {
            return;
        }
        let multi_select = conversation.questions[0].questions[question].multi_select;
        let Some(draft) = conversation.question_state.as_mut() else {
            return;
        };
        let Some(picks) = draft.picks.get_mut(question) else {
            return;
        };
        match picks.iter().position(|picked| picked == &label) {
            Some(position) => {
                picks.remove(position);
            }
            None => {
                if !multi_select {
                    picks.clear();
                }
                picks.push(label);
            }
        }
        if let Some(field) = draft.fields.get(question) {
            field.update(cx, |field, cx| field.set_value(String::new(), cx));
        }
        cx.notify();
    }

    /// Rebuilds the answer draft for the oldest pending question: fresh
    /// picks and one text field per question.
    fn refresh_question_state(conversation: &mut Conversation, cx: &mut Context<Self>) {
        conversation.question_state = conversation.questions.first().map(|request| QuestionState {
            picks: vec![Vec::new(); request.questions.len()],
            fields: request
                .questions
                .iter()
                .enumerate()
                .map(|(index, _)| {
                    cx.new(|cx| SearchField::with_id(format!("question-field-{index}"), cx))
                })
                .collect(),
        });
    }

    /// Opens or closes the model picker modal when the prompt's selector
    /// chip is clicked. Only conversations that have not started expand.
    fn on_selector_toggled(
        &mut self,
        prompt: &Entity<TextArea>,
        _: &ToggleSelector,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(conversation) = self
            .projects
            .iter()
            .flat_map(|project| project.conversations.iter())
            .find(|conversation| &conversation.prompt == prompt)
        else {
            return;
        };
        if !conversation.messages.is_empty() {
            return;
        }
        if self.modal_open {
            self.close_modal(window, cx);
        } else {
            self.open_modal(window, cx);
        }
    }

    /// Opens the model picker for the selected conversation, focusing its
    /// search field and starting pi's catalog load if it has not run yet.
    fn open_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conversation) = self.selected_conversation() else {
            return;
        };
        if !conversation.messages.is_empty() {
            return;
        }
        let rails = self.modal_rails();
        let rail = self
            .modal_rail_for(conversation, &rails)
            .min(rails.len().saturating_sub(1));
        let highlight = self
            .modal_choices(conversation, rail, "")
            .iter()
            .position(|choice| choice.row.selected)
            .unwrap_or(0);
        self.modal_open = true;
        self.modal_rail = rail;
        self.modal_highlight = highlight;
        self.search
            .update(cx, |search, cx| search.set_value(String::new(), cx));
        self.modal_scroll.set_offset(point(px(0.), px(0.)));
        self.ensure_pi_models_loaded(window, cx);
        self.ensure_agy_models_loaded(window, cx);
        let focus = self.search.focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    /// Closes the model picker and gives typing focus back to the prompt.
    pub(crate) fn close_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.modal_open {
            return;
        }
        self.modal_open = false;
        if let Some(focus) = self
            .selected_conversation()
            .map(|conversation| conversation.prompt.focus_handle(cx))
        {
            window.focus(&focus, cx);
        }
        cx.notify();
    }

    // --- File mentions -----------------------------------------------------

    /// Opens, refreshes or closes the file picker as the prompt's text
    /// forms or drops an `@` mention query.
    fn on_mention_trigger(
        &mut self,
        prompt: &Entity<TextArea>,
        event: &MentionTrigger,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(trigger) = &event.trigger else {
            if self
                .mention
                .as_ref()
                .is_some_and(|mention| mention.prompt == *prompt)
            {
                self.close_mention(window, cx);
            }
            // The token is gone; a later `@` may open the picker again.
            self.mention_dismissed = None;
            return;
        };
        // The picker was dismissed for this exact `@`; stay closed until
        // the token ends or a new one starts, so escape is respected.
        if self.mention_dismissed == Some((prompt.entity_id(), trigger.at)) {
            return;
        }
        self.mention_dismissed = None;
        let Some(at) = self.find_conversation(prompt) else {
            return;
        };
        let root = self.projects[at.project].conversations[at.conversation]
            .path(&self.projects[at.project].path)
            .to_path_buf();
        let was_open = self
            .mention
            .as_ref()
            .is_some_and(|mention| mention.prompt == *prompt);
        // A fresh open or a new query reshapes the list, so the highlight
        // starts over: a stale index would point past the shorter results
        // and Enter would then select nothing.
        let list_changed = !was_open
            || self
                .mention
                .as_ref()
                .is_some_and(|mention| mention.query != trigger.query);
        self.mention = Some(MentionState {
            prompt: prompt.clone(),
            at: trigger.at,
            end: trigger.end,
            query: trigger.query.clone(),
            root: root.clone(),
        });
        if list_changed {
            self.mention_highlight = 0;
            // The highlight is back on the first row, so bring the scroll
            // along; a reshaped list would otherwise leave it off-screen.
            self.mention_scroll.set_offset(point(px(0.), px(0.)));
        }
        if !was_open {
            self.ensure_mention_listing(root, window, cx);
        }
        // The picker is open: while it is, the prompt's navigation keys
        // drive the list instead of the cursor.
        prompt.update(cx, |prompt, cx| prompt.set_mention_open(true, cx));
        cx.notify();
    }

    /// Drives the open picker from the prompt's navigation keys, which
    /// the prompt forwards here while the picker is open.
    fn on_mention_key(
        &mut self,
        prompt: &Entity<TextArea>,
        event: &MentionKeyEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self
            .mention
            .as_ref()
            .is_some_and(|mention| mention.prompt == *prompt)
        {
            return;
        }
        match event.key {
            MentionKey::Up => self.mention_up(cx),
            MentionKey::Down => self.mention_down(cx),
            MentionKey::Select => self.mention_select(window, cx),
            MentionKey::Dismiss => self.dismiss_mention(window, cx),
        }
    }

    /// Closes the file picker and gives typing focus back to the prompt.
    pub(crate) fn close_mention(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(mention) = self.mention.take() else {
            return;
        };
        let prompt = mention.prompt.clone();
        prompt.update(cx, |prompt, cx| prompt.set_mention_open(false, cx));
        let focus = prompt.focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    /// Closes the picker because the user dismissed it, remembering the
    /// `@` so typing on in the same token does not immediately reopen it.
    pub(crate) fn dismiss_mention(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(mention) = &self.mention {
            self.mention_dismissed = Some((mention.prompt.entity_id(), mention.at));
        }
        self.close_mention(window, cx);
    }

    pub(crate) fn mention_up(&mut self, cx: &mut Context<Self>) {
        self.move_mention_highlight(-1, cx);
    }

    pub(crate) fn mention_down(&mut self, cx: &mut Context<Self>) {
        self.move_mention_highlight(1, cx);
    }

    fn move_mention_highlight(&mut self, delta: isize, cx: &mut Context<Self>) {
        let len = self.mention_row_count();
        if len == 0 {
            return;
        }
        let moved = self.mention_highlight as isize + delta;
        self.mention_highlight = moved.clamp(0, len as isize - 1) as usize;
        // Keep the selection in view: past the first screenful, moving the
        // highlight would otherwise leave it scrolled out of sight.
        self.mention_scroll.scroll_to_item(self.mention_highlight);
        cx.notify();
    }

    /// The rows the current query matches.
    fn mention_row_count(&self) -> usize {
        let Some(mention) = &self.mention else {
            return 0;
        };
        let Some(files) = self.mention_cache.get(&mention.root) else {
            return 0;
        };
        mentions::rank_paths(files, &mention.query).len()
    }

    /// Confirms the picker with enter, running the highlighted file.
    pub(crate) fn mention_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let highlight = self.mention_highlight;
        self.mention_select_ix(highlight, window, cx);
    }

    /// Replaces the prompt's `@query` with the picked file's path and
    /// closes the picker.
    pub(crate) fn mention_select_ix(
        &mut self,
        ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(mention) = self.mention.clone() else {
            return;
        };
        let Some(files) = self.mention_cache.get(&mention.root) else {
            // The listing is still running; there is nothing to pick.
            return;
        };
        let ranked = mentions::rank_paths(files, &mention.query);
        let Some(&file_ix) = ranked.get(ix) else {
            return;
        };
        let path = files[file_ix].clone();
        let (prompt, at, end) = (mention.prompt.clone(), mention.at, mention.end);
        self.mention = None;
        prompt.update(cx, |prompt, cx| {
            prompt.set_mention_open(false, cx);
            prompt.silence_mention_trigger();
            prompt.replace_range(at..end, &format!("@{path}"), window, cx);
        });
        let focus = prompt.focus_handle(cx);
        window.focus(&focus, cx);
        cx.notify();
    }

    /// Fills the picker's file listing on a background thread. Each fresh
    /// open drops the cached snapshot first and re-lists, so the picker
    /// shows its loading state instead of a folder the agent or the user
    /// may have changed while the app was open. The in-flight guard keeps
    /// one walk per folder at a time; the cache then holds the fresh
    /// listing for filtering between keystrokes.
    fn ensure_mention_listing(
        &mut self,
        root: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        // Drop the cached snapshot before anything else: until the fresh
        // scan lands the picker must not offer files it may have removed.
        self.mention_cache.remove(&root);
        if self.mention_listing.as_deref() == Some(root.as_path()) {
            return;
        }
        self.mention_listing = Some(root.clone());
        cx.spawn_in(window, async move |workspace, cx| {
            let (result_tx, mut result_rx) = mpsc::unbounded_channel();
            let (run_root, tx) = (root.clone(), result_tx);
            std::thread::spawn(move || {
                let _ = tx.send(mentions::list_files(&run_root));
            });
            let files = result_rx.recv().await.unwrap_or_default();
            workspace
                .update(cx, |workspace, cx| {
                    workspace.mention_cache.insert(root.clone(), files);
                    if workspace.mention_listing.as_deref() == Some(root.as_path()) {
                        workspace.mention_listing = None;
                    }
                    // A picker still open on this folder sees its list now.
                    if workspace
                        .mention
                        .as_ref()
                        .is_some_and(|mention| mention.root == root)
                    {
                        // The fresh listing restarts the highlight, so the
                        // scroll follows it back to the first row.
                        workspace.mention_highlight = 0;
                        workspace.mention_scroll.set_offset(point(px(0.), px(0.)));
                        cx.notify();
                    }
                })
                .ok();
        })
        .detach();
    }

    /// Everything the file picker renders, prepared for [`mention_list`].
    fn mention_data(&self) -> Option<MentionListData> {
        let mention = self.mention.as_ref()?;
        let rows = match self.mention_cache.get(&mention.root) {
            Some(files) => mentions::rank_paths(files, &mention.query)
                .into_iter()
                .map(|ix| MentionRow {
                    path: SharedString::from(files[ix].clone()),
                })
                .collect(),
            None => Vec::new(),
        };
        let notice = if !self.mention_cache.contains_key(&mention.root) {
            Some(SharedString::from("Loading files…"))
        } else if rows.is_empty() {
            Some(SharedString::from(if mention.query.trim().is_empty() {
                "No files found"
            } else {
                "No matching files"
            }))
        } else {
            None
        };
        let highlight = self.mention_highlight.min(rows.len().saturating_sub(1));
        Some(MentionListData {
            rows,
            highlight,
            notice,
            scroll: self.mention_scroll.clone(),
            scrollbar: self.mention_scrollbar.clone(),
        })
    }

    /// The prompt with the mention picker floating directly above it,
    /// when a picker is open for this conversation. Positioning the list
    /// relative to the prompt keeps it attached in both the centered and
    /// the pinned layouts.
    fn render_prompt_with_mentions(
        &self,
        prompt: Entity<TextArea>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let picker = self
            .mention
            .as_ref()
            .filter(|mention| mention.prompt == prompt)
            .and_then(|_| self.mention_data());
        let mut element = div().relative().w_full().child(prompt);
        if let Some(data) = picker {
            element = element.child(
                div()
                    .absolute()
                    .bottom_full()
                    .left_0()
                    .right_0()
                    .mb_2()
                    .child(mention_list(&data, cx)),
            );
        }
        element
    }

    pub(crate) fn modal_up(&mut self, cx: &mut Context<Self>) {
        self.move_highlight(-1, cx);
    }

    pub(crate) fn modal_down(&mut self, cx: &mut Context<Self>) {
        self.move_highlight(1, cx);
    }

    fn move_highlight(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(conversation) = self.selected_conversation() else {
            return;
        };
        let query = self.search.read(cx).value().to_string();
        let len = self
            .modal_choices(conversation, self.modal_rail, &query)
            .len();
        if len == 0 {
            return;
        }
        let moved = self.modal_highlight as isize + delta;
        self.modal_highlight = moved.clamp(0, len as isize - 1) as usize;
        cx.notify();
    }

    /// Runs the highlighted model, confirming the picker with enter.
    pub(crate) fn modal_select(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(conversation) = self.selected_conversation() else {
            return;
        };
        let query = self.search.read(cx).value().to_string();
        let choices = self.modal_choices(conversation, self.modal_rail, &query);
        let ix = self.modal_highlight.min(choices.len().saturating_sub(1));
        let Some(choice) = choices.get(ix) else {
            return;
        };
        self.apply_choice(choice, window, cx);
    }

    /// Runs the conversation on a picked model and closes the picker.
    pub(crate) fn pick_model(
        &mut self,
        rail_ix: usize,
        row_ix: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(conversation) = self.selected_conversation() else {
            return;
        };
        let query = self.search.read(cx).value().to_string();
        let choices = self.modal_choices(conversation, rail_ix, &query);
        let Some(choice) = choices.get(row_ix) else {
            return;
        };
        self.apply_choice(choice, window, cx);
    }

    /// Runs the conversation on a picked model, closing the picker.
    fn apply_choice(&mut self, choice: &ModalChoice, window: &mut Window, cx: &mut Context<Self>) {
        let Some(selection) = self.selected else {
            return;
        };
        let Some(conversation) = self.conversation(selection) else {
            return;
        };
        if !conversation.messages.is_empty() {
            return;
        }
        let thinking = conversation.model.thinking();
        let model = match (&choice.claude, &choice.pi, &choice.agy) {
            (Some(model), _, _) => AgentModel::Claude {
                model: model.clone(),
                thinking,
            },
            (None, Some((provider, model, reasoning)), _) => AgentModel::Pi {
                provider: provider.clone(),
                model: model.clone(),
                // A model that cannot reason has nothing to think about.
                thinking: if *reasoning {
                    thinking
                } else {
                    ThinkingEffort::Off
                },
            },
            (None, None, Some(model)) => AgentModel::Antigravity {
                model: model.clone(),
                thinking,
            },
            (None, None, None) => return,
        };
        let conversation =
            &mut self.projects[selection.project].conversations[selection.conversation];
        conversation.agent_kind = choice.agent;
        conversation.model = model;
        let (provider, name, thinking) = selector_info(&conversation.model);
        conversation.prompt.update(cx, |prompt, cx| {
            // The conversation has not started yet, so the chip stays openable:
            // picking a model is not the last word on it.
            prompt.set_selector_info(provider, name, thinking, true, cx)
        });
        self.store
            .set_conversation_agent(conversation.db_id, &stored_agent(&conversation.model));
        self.close_modal(window, cx);
    }

    /// Sets the conversation's thinking effort, keeping the picker open.
    pub(crate) fn pick_thinking(&mut self, effort: ThinkingEffort, cx: &mut Context<Self>) {
        let Some(selection) = self.selected else {
            return;
        };
        let Some(conversation) = self.conversation(selection) else {
            return;
        };
        if !conversation.messages.is_empty() || conversation.model.thinking() == effort {
            return;
        }
        let conversation =
            &mut self.projects[selection.project].conversations[selection.conversation];
        conversation.model = conversation.model.with_thinking(effort);
        let (provider, name, thinking) = selector_info(&conversation.model);
        conversation.prompt.update(cx, |prompt, cx| {
            prompt.set_selector_info(provider, name, thinking, true, cx)
        });
        self.store
            .set_conversation_agent(conversation.db_id, &stored_agent(&conversation.model));
        cx.notify();
    }

    /// Switches the picker's provider rail, retrying a failed catalog load.
    pub(crate) fn select_rail(&mut self, ix: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(state) = self.modal_rails().get(ix).map(|rail| rail.state) else {
            return;
        };
        match state {
            RailState::Loading => return,
            RailState::Failed => {
                // The rails are ordered Claude, Antigravity, then pi's
                // providers, so index 1 is the one to retry.
                if ix == 1 {
                    self.agy_models = AntigravityModelsState::NotLoaded;
                    self.ensure_agy_models_loaded(window, cx);
                } else {
                    self.pi_models = PiModelsState::NotLoaded;
                    self.ensure_pi_models_loaded(window, cx);
                }
                return;
            }
            RailState::Ready => {}
        }
        if ix == self.modal_rail {
            return;
        }
        self.modal_rail = ix;
        if let Some(conversation) = self.selected_conversation() {
            let query = self.search.read(cx).value().to_string();
            self.modal_highlight = self
                .modal_choices(conversation, ix, &query)
                .iter()
                .position(|choice| choice.row.selected)
                .unwrap_or(0);
        }
        cx.notify();
    }

    /// The picker's provider rail: Claude first, then Antigravity, then
    /// pi's providers as the catalogs load; a placeholder stands in while
    /// one is missing.
    fn modal_rails(&self) -> Vec<ModalRail> {
        let mut rails = vec![
            ModalRail {
                label: "Claude".into(),
                state: RailState::Ready,
            },
            ModalRail {
                label: "Antigravity".into(),
                state: match &self.agy_models {
                    AntigravityModelsState::Loaded(_) => RailState::Ready,
                    AntigravityModelsState::Failed(_) => RailState::Failed,
                    _ => RailState::Loading,
                },
            },
        ];
        match &self.pi_models {
            PiModelsState::Loaded(models) => {
                rails.extend(self.pi_providers_from(models).into_iter().map(|provider| {
                    ModalRail {
                        label: provider,
                        state: RailState::Ready,
                    }
                }));
            }
            PiModelsState::Failed(_) => rails.push(ModalRail {
                label: "Pi".into(),
                state: RailState::Failed,
            }),
            _ => rails.push(ModalRail {
                label: "Pi".into(),
                state: RailState::Loading,
            }),
        }
        rails
    }

    /// pi's model catalog state, read by the settings window's model list.
    pub(crate) fn pi_models(&self) -> &PiModelsState {
        &self.pi_models
    }

    /// Antigravity's model catalog state, read by the settings window's
    /// model list.
    pub(crate) fn agy_models(&self) -> &AntigravityModelsState {
        &self.agy_models
    }

    fn pi_providers(&self) -> Vec<SharedString> {
        match &self.pi_models {
            PiModelsState::Loaded(models) => self.pi_providers_from(models),
            _ => Vec::new(),
        }
    }

    fn pi_providers_from(&self, models: &[PiModel]) -> Vec<SharedString> {
        let mut providers: Vec<SharedString> = Vec::new();
        for model in models {
            let provider = SharedString::from(model.provider.clone());
            if !providers.contains(&provider) {
                providers.push(provider);
            }
        }
        providers
    }

    /// The rail index the picker opens on: the catalog serving the
    /// conversation's current model.
    fn modal_rail_for(&self, conversation: &Conversation, rails: &[ModalRail]) -> usize {
        match &conversation.model {
            AgentModel::Claude { .. } => 0,
            AgentModel::Antigravity { .. } => 1,
            AgentModel::Pi { provider, .. } => {
                let providers = self.pi_providers();
                providers
                    .iter()
                    .position(|known| known == provider)
                    .map_or(0, |ix| ix + 2)
            }
        }
        .min(rails.len().saturating_sub(1))
    }

    /// The model rows the picker offers on a rail, filtered by the query.
    fn modal_choices(
        &self,
        conversation: &Conversation,
        rail_ix: usize,
        query: &str,
    ) -> Vec<ModalChoice> {
        let rails = self.modal_rails();
        let Some(rail) = rails.get(rail_ix) else {
            return Vec::new();
        };
        if rail.state != RailState::Ready {
            return Vec::new();
        }
        let query = query.to_lowercase();
        let mut choices = Vec::new();
        if rail_ix == 0 {
            for model in Self::claude_model_choices() {
                let selected = match &conversation.model {
                    AgentModel::Claude { model: current, .. } => *current == model,
                    _ => false,
                };
                if !selected
                    && !query.is_empty()
                    && !model.display_name().to_lowercase().contains(&query)
                    && !model.cli_arg().to_lowercase().contains(&query)
                {
                    continue;
                }
                choices.push(ModalChoice {
                    agent: AgentKind::Claude,
                    claude: Some(model.clone()),
                    pi: None,
                    agy: None,
                    row: ModalModelRow {
                        name: model.display_name().into(),
                        detail: None,
                        selected,
                    },
                });
            }
        } else if rail_ix == 1 {
            if let AntigravityModelsState::Loaded(models) = &self.agy_models {
                for model in models {
                    let selected = match &conversation.model {
                        AgentModel::Antigravity { model: current, .. } => {
                            current.as_str() == model.id.as_str()
                        }
                        _ => false,
                    };
                    if !selected
                        && !query.is_empty()
                        && !model.name.to_lowercase().contains(&query)
                        && !model.id.to_lowercase().contains(&query)
                    {
                        continue;
                    }
                    let name = if model.name.trim().is_empty() {
                        SharedString::from(model.id.clone())
                    } else {
                        model.name.clone().into()
                    };
                    let detail = (model.name.trim() != model.id.as_str())
                        .then(|| SharedString::from(model.id.clone()));
                    choices.push(ModalChoice {
                        agent: AgentKind::Antigravity,
                        claude: None,
                        pi: None,
                        agy: Some(SharedString::from(model.id.clone())),
                        row: ModalModelRow {
                            name,
                            detail,
                            selected,
                        },
                    });
                }
            }
        } else {
            let providers = self.pi_providers();
            let Some(provider) = providers.get(rail_ix - 2) else {
                return Vec::new();
            };
            if let PiModelsState::Loaded(models) = &self.pi_models {
                for model in models
                    .iter()
                    .filter(|model| model.provider.as_str() == provider.as_str())
                {
                    let selected = match &conversation.model {
                        AgentModel::Pi {
                            provider: p,
                            model: m,
                            ..
                        } => {
                            p.as_str() == model.provider.as_str() && m.as_str() == model.id.as_str()
                        }
                        _ => false,
                    };
                    if !selected
                        && !query.is_empty()
                        && !model.name.to_lowercase().contains(&query)
                        && !model.id.to_lowercase().contains(&query)
                    {
                        continue;
                    }
                    let name = if model.name.trim().is_empty() {
                        SharedString::from(model.id.clone())
                    } else {
                        model.name.clone().into()
                    };
                    let detail = (model.name.trim() != model.id.as_str())
                        .then(|| SharedString::from(model.id.clone()));
                    choices.push(ModalChoice {
                        agent: AgentKind::Pi,
                        claude: None,
                        pi: Some((
                            provider.clone(),
                            SharedString::from(model.id.clone()),
                            model.reasoning,
                        )),
                        agy: None,
                        row: ModalModelRow {
                            name,
                            detail,
                            selected,
                        },
                    });
                }
            }
        }
        choices
    }

    /// The thinking levels offered, with the level in use marked. A model
    /// that cannot reason offers only `Off`.
    fn thinking_choices(&self, conversation: &Conversation) -> Vec<(ThinkingEffort, bool)> {
        let current = conversation.model.thinking();
        let reasoning = match &conversation.model {
            AgentModel::Claude { .. } => true,
            AgentModel::Antigravity { .. } => true,
            AgentModel::Pi {
                provider, model, ..
            } => self.pi_reasoning(provider, model),
        };
        if !reasoning {
            return vec![(ThinkingEffort::Off, true)];
        }
        ThinkingEffort::ALL
            .into_iter()
            .map(|effort| (effort, effort == current))
            .collect()
    }

    /// Whether a pi model reasons, according to the loaded catalog.
    fn pi_reasoning(&self, provider: &SharedString, model: &SharedString) -> bool {
        match &self.pi_models {
            PiModelsState::Loaded(models) => models
                .iter()
                .find(|candidate| {
                    candidate.provider.as_str() == provider.as_str()
                        && candidate.id.as_str() == model.as_str()
                })
                .is_none_or(|candidate| candidate.reasoning),
            _ => true,
        }
    }

    /// Everything the picker modal renders, prepared from the workspace's
    /// current state.
    fn modal_data(&self, conversation: &Conversation, cx: &App) -> ModelModalData {
        let rails = self.modal_rails();
        let active_rail = self.modal_rail.min(rails.len().saturating_sub(1));
        let query = self.search.read(cx).value().to_string();
        let choices = self.modal_choices(conversation, active_rail, &query);
        let highlight = self.modal_highlight.min(choices.len().saturating_sub(1));
        let notice = match rails.get(active_rail).map(|rail| rail.state) {
            Some(RailState::Loading) => Some(SharedString::from("Loading models…")),
            Some(RailState::Failed) => match active_rail {
                1 => match &self.agy_models {
                    AntigravityModelsState::Failed(err) => Some(SharedString::from(format!(
                        "Couldn't load Antigravity's models: {err}"
                    ))),
                    _ => Some(SharedString::from("Couldn't load Antigravity's models.")),
                },
                _ => match &self.pi_models {
                    PiModelsState::Failed(err) => Some(SharedString::from(format!(
                        "Couldn't load pi's models: {err}"
                    ))),
                    _ => Some(SharedString::from("Couldn't load pi's models.")),
                },
            },
            _ => None,
        };
        ModelModalData {
            rails,
            active_rail,
            rows: choices.into_iter().map(|choice| choice.row).collect(),
            highlight,
            thinking: self.thinking_choices(conversation),
            badge: conversation.model.label(),
            notice,
            scroll: self.modal_scroll.clone(),
            scrollbar: self.modal_scrollbar.clone(),
        }
    }

    /// Fills pi's model catalog once, on a background task, the first time
    /// the model picker needs it.
    pub(crate) fn ensure_pi_models_loaded(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // A failed fill is retryable, so the retry control can re-enter here.
        if !matches!(
            self.pi_models,
            PiModelsState::NotLoaded | PiModelsState::Failed(_)
        ) {
            return;
        }
        self.pi_models = PiModelsState::Loading;
        cx.spawn_in(window, async move |this, cx| {
            let mut results = pi::list_models();
            let state = match results.recv().await {
                Some(Ok(models)) => PiModelsState::Loaded(models),
                Some(Err(err)) => PiModelsState::Failed(err),
                None => PiModelsState::Failed("pi stopped answering while listing models".into()),
            };
            this.update(cx, |this, cx| {
                this.pi_models = state;
                // A pi conversation that opened while the catalog was still
                // loading lands on its provider's rail once it arrives.
                if this.modal_open && this.modal_rail == 0 {
                    let rail = this
                        .selected_conversation()
                        .map(|conversation| this.modal_rail_for(conversation, &this.modal_rails()))
                        .unwrap_or(0);
                    if rail != 0 {
                        this.modal_rail = rail;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Fills Antigravity's model catalog on a background task, the first time
    /// the model picker or the settings window needs it. A failed fill is
    /// retried on the next need, so the retry control can re-enter here.
    pub(crate) fn ensure_agy_models_loaded(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(
            self.agy_models,
            AntigravityModelsState::NotLoaded | AntigravityModelsState::Failed(_)
        ) {
            return;
        }
        self.agy_models = AntigravityModelsState::Loading;
        cx.spawn_in(window, async move |this, cx| {
            let mut results = antigravity::list_models();
            let state = match results.recv().await {
                Some(Ok(models)) => AntigravityModelsState::Loaded(models),
                Some(Err(err)) => AntigravityModelsState::Failed(err),
                None => AntigravityModelsState::Failed(
                    "Antigravity stopped answering while listing models".into(),
                ),
            };
            this.update(cx, |this, cx| {
                this.agy_models = state;
                // An Antigravity conversation that opened while the catalog
                // was still loading lands on its rail once it arrives.
                if this.modal_open && this.modal_rail == 0 {
                    let rail = this
                        .selected_conversation()
                        .map(|conversation| this.modal_rail_for(conversation, &this.modal_rails()))
                        .unwrap_or(0);
                    if rail != 0 {
                        this.modal_rail = rail;
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn toggle_project(&mut self, project: usize, cx: &mut Context<Self>) {
        if let Some(project) = self.projects.get_mut(project) {
            project.expanded = !project.expanded;
            self.store
                .set_project_expanded(project.db_id, project.expanded);
            cx.notify();
        }
    }

    fn open_context_menu(
        &mut self,
        target: MenuTarget,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        self.context_menu = Some(ContextMenu { target, position });
        cx.notify();
    }

    fn close_context_menu(&mut self, cx: &mut Context<Self>) {
        if self.context_menu.take().is_some() {
            cx.notify();
        }
    }

    /// Copies the conversation's text selection — the context menu's Copy
    /// item and cmd-c both land here.
    fn copy_text_selection(&mut self, cx: &mut Context<Self>) {
        self.close_context_menu(cx);
        if let Some(text) = self.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    /// The selected text, resolved against the registry the last render
    /// built.
    fn selected_text(&self) -> Option<String> {
        let selection = self.text_store.selection()?;
        resolve_selection(&selection, &self.text_registry)
    }

    /// The copy chord — cmd-c on macOS, ctrl-c on Linux and Windows — copies
    /// the conversation's text selection. Registered as a global keystroke
    /// interceptor, so it runs before the key bindings: a selection in the
    /// prompt always wins, and anything else — a modal, no selection — falls
    /// through to the normal dispatch.
    pub fn handle_copy_keystroke(&mut self, event: &KeystrokeEvent, cx: &mut Context<Self>) {
        let modifiers = &event.keystroke.modifiers;
        // The chord is the platform's secondary modifier — cmd on macOS,
        // control elsewhere — and nothing else, so ctrl-cmd-c and friends
        // fall through untouched.
        if event.keystroke.key != "c"
            || !modifiers.secondary(cx)
            || modifiers.number_of_modifiers() != 1
        {
            return;
        }
        if self.modal_open || !self.text_store.has_selection() {
            return;
        }
        if let Some(conversation) = self.selected_conversation()
            && conversation.prompt.read(cx).has_selection()
        {
            return;
        }
        let Some(text) = self.selected_text() else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        cx.stop_propagation();
    }

    fn find_conversation(&self, prompt: &Entity<TextArea>) -> Option<Selection> {
        self.projects.iter().enumerate().find_map(|(project, p)| {
            let conversation = p.conversations.iter().position(|c| &c.prompt == prompt)?;
            Some(Selection {
                project,
                conversation,
            })
        })
    }

    /// Asks before deleting the context menu's target, since a worktree's
    /// uncommitted work cannot be recovered.
    fn confirm_delete(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(menu) = self.context_menu.take() else {
            return;
        };
        cx.notify();
        let (message, detail) = match &menu.target {
            MenuTarget::Text => return,
            MenuTarget::Conversation(prompt) => {
                let Some(selection) = self.find_conversation(prompt) else {
                    return;
                };
                let conversation =
                    &self.projects[selection.project].conversations[selection.conversation];
                let detail = match &conversation.workdir {
                    Workdir::Worktree { path, .. } => format!(
                        "Its history will be deleted, and its worktree at {} removed with \
                         `git worktree remove --force`, discarding any uncommitted changes \
                         there. The project folder is not touched.\n\n\
                         This is NOT reversible.",
                        display_path(path)
                    ),
                    Workdir::Project => "Its history will be deleted. The project folder \
                                         is not touched.\n\nThis is NOT reversible."
                        .to_string(),
                };
                (format!("Delete “{}”?", conversation.title), detail)
            }
            MenuTarget::Project(path) => {
                let Some(project) = self.projects.iter().find(|p| &p.path == path) else {
                    return;
                };
                let count = project.conversations.len();
                let worktrees = project
                    .conversations
                    .iter()
                    .filter(|c| matches!(c.workdir, Workdir::Worktree { .. }))
                    .count();
                let mut detail = format!(
                    "{count} conversation{} will be deleted",
                    if count == 1 { "" } else { "s" }
                );
                if worktrees > 0 {
                    detail.push_str(&format!(
                        ", and {worktrees} worktree{} removed with `git worktree remove \
                         --force`, discarding any uncommitted changes in them",
                        if worktrees == 1 { "" } else { "s" }
                    ));
                }
                detail.push_str(&format!(
                    ". The project folder {} stays on disk.\n\nThis is NOT reversible.",
                    display_path(&project.path)
                ));
                (
                    format!("Remove “{}” from MultiCoder?", project.name),
                    detail,
                )
            }
        };
        let answer = window.prompt(
            PromptLevel::Warning,
            &message,
            Some(&detail),
            &["Delete", "Cancel"],
            cx,
        );
        let target = menu.target;
        cx.spawn_in(window, async move |this, cx| {
            if answer.await != Ok(0) {
                return;
            }
            this.update_in(cx, |this, window, cx| match target {
                MenuTarget::Conversation(prompt) => this.delete_conversation(&prompt, window, cx),
                MenuTarget::Project(path) => this.delete_project(&path, window, cx),
                MenuTarget::Text => {}
            })
            .ok();
        })
        .detach();
    }

    /// Replaces a selection that was just deleted, focusing the new one's
    /// prompt since the deleted prompt held focus.
    fn reselect(&mut self, next: Option<Selection>, window: &mut Window, cx: &mut Context<Self>) {
        self.modal_open = false;
        self.mention = None;
        self.mention_dismissed = None;
        self.selected = None;
        self.text_store.clear();
        match next {
            Some(next) => self.select(next, window, cx),
            None => cx.notify(),
        }
    }

    /// Every open project folder: worktree removal must never touch one.
    fn project_paths(&self) -> Vec<PathBuf> {
        self.projects.iter().map(|p| p.path.clone()).collect()
    }

    /// Forgets a conversation and removes its worktree from disk. Dropping
    /// the conversation drops its session, which stops the agent's CLI.
    fn delete_conversation(
        &mut self,
        prompt: &Entity<TextArea>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(at) = self.find_conversation(prompt) else {
            return;
        };
        let protected = self.project_paths();
        let project = &mut self.projects[at.project];
        let mut conversation = project.conversations.remove(at.conversation);
        if self
            .mention
            .as_ref()
            .is_some_and(|mention| mention.prompt == conversation.prompt)
        {
            self.mention = None;
            self.mention_dismissed = None;
        }
        let remaining = project.conversations.len();
        let project_path = project.path.clone();
        self.store.delete_conversation(conversation.db_id);
        // Stop the agent before its folder goes.
        drop(conversation.agent.take());

        if let Some(selected) = &mut self.selected
            && selected.project == at.project
        {
            if selected.conversation == at.conversation {
                let next = (remaining > 0).then(|| Selection {
                    project: at.project,
                    conversation: at.conversation.min(remaining - 1),
                });
                self.reselect(next, window, cx);
            } else if selected.conversation > at.conversation {
                selected.conversation -= 1;
            }
        }

        if let Workdir::Worktree { path, .. } = conversation.workdir {
            worktree::remove_in_background(
                vec![Removal {
                    project: project_path,
                    worktree: path,
                }],
                protected,
            );
        }
        cx.notify();
    }

    /// Removes a project from the app — never from disk — together with
    /// its conversations and their worktrees.
    fn delete_project(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let Some(ix) = self.projects.iter().position(|p| p.path == path) else {
            return;
        };
        let protected = self.project_paths();
        let mut project = self.projects.remove(ix);
        if project.conversations.iter().any(|conversation| {
            self.mention
                .as_ref()
                .is_some_and(|mention| mention.prompt == conversation.prompt)
        }) {
            self.mention = None;
            self.mention_dismissed = None;
        }
        self.store.delete_project(project.db_id);
        // Stop the agents before their folders go.
        for conversation in &mut project.conversations {
            drop(conversation.agent.take());
        }

        if let Some(selected) = &mut self.selected {
            if selected.project == ix {
                let next = self
                    .projects
                    .iter()
                    .position(|p| !p.conversations.is_empty())
                    .map(|project| Selection {
                        project,
                        conversation: 0,
                    });
                self.reselect(next, window, cx);
            } else if selected.project > ix {
                selected.project -= 1;
            }
        }

        let removals = project
            .conversations
            .into_iter()
            .filter_map(|conversation| match conversation.workdir {
                Workdir::Worktree { path, .. } => Some(Removal {
                    project: project.path.clone(),
                    worktree: path,
                }),
                Workdir::Project => None,
            })
            .collect();
        worktree::remove_in_background(removals, protected);
        cx.notify();
    }

    fn render_context_menu(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let menu = self.context_menu.as_ref()?;
        let item: AnyElement = match &menu.target {
            MenuTarget::Text => div()
                .id("context-copy")
                .px_2()
                .py_1()
                .rounded_sm()
                .text_sm()
                .cursor_pointer()
                .hover(|style| style.bg(rgb(0x45475a)))
                .child("Copy")
                .on_click(cx.listener(|this, _, _, cx| this.copy_text_selection(cx)))
                .into_any_element(),
            MenuTarget::Project(_) | MenuTarget::Conversation(_) => div()
                .id("context-delete")
                .px_2()
                .py_1()
                .rounded_sm()
                .text_sm()
                .text_color(rgb(0xf38ba8))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(0x45475a)))
                .child("Delete")
                .on_click(cx.listener(|this, _, window, cx| this.confirm_delete(window, cx)))
                .into_any_element(),
        };
        Some(
            deferred(
                anchored().position(menu.position).snap_to_window().child(
                    div()
                        .occlude()
                        .min_w(px(160.))
                        .p_1()
                        .rounded_md()
                        .border_1()
                        .border_color(rgb(0x45475a))
                        .bg(rgb(0x313244))
                        .shadow_lg()
                        // Keep a press on the menu's items from reaching
                        // whatever is underneath — a press on the
                        // conversation would dismiss the very selection
                        // the Copy item acts on.
                        .on_mouse_down(MouseButton::Left, |_: &MouseDownEvent, _, cx: &mut App| {
                            cx.stop_propagation()
                        })
                        .on_mouse_down_out(
                            cx.listener(|this, _, _, cx| this.close_context_menu(cx)),
                        )
                        .child(item),
                ),
            )
            .with_priority(1)
            .into_any_element(),
        )
    }

    fn render_project(&self, ix: usize, project: &Project, cx: &mut Context<Self>) -> AnyElement {
        let group = SharedString::from(format!("project-header-{ix}"));
        let holds_selection = self.selected.is_some_and(|selected| selected.project == ix);

        let menu_path = project.path.clone();
        let header = div()
            .group(group.clone())
            .flex()
            .items_center()
            .rounded_md()
            .hover(|style| style.bg(rgb(0x1e1e2e)))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    let target = MenuTarget::Project(menu_path.clone());
                    this.open_context_menu(target, event.position, cx)
                }),
            )
            .child(
                div()
                    .id("toggle")
                    .flex()
                    .flex_1()
                    .min_w_0()
                    .items_center()
                    .gap_1p5()
                    .pl_2()
                    .py_1p5()
                    .text_sm()
                    .cursor_pointer()
                    .text_color(if holds_selection && !project.expanded {
                        rgb(0xcdd6f4)
                    } else {
                        rgb(0xa6adc8)
                    })
                    .child(
                        div()
                            .flex_none()
                            .w(px(12.))
                            .text_xs()
                            .text_color(rgb(0x6c7086))
                            .child(if project.expanded { "▾" } else { "▸" }),
                    )
                    .child(div().truncate().child(project.name.clone()))
                    .on_click(cx.listener(move |this, _, _, cx| this.toggle_project(ix, cx))),
            )
            .child(
                div()
                    .id("new-conversation")
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .size(px(22.))
                    .mr_1()
                    .rounded_sm()
                    .text_color(rgb(0x6c7086))
                    .cursor_pointer()
                    .opacity(0.)
                    .group_hover(group, |style| style.opacity(1.))
                    .hover(|style| style.bg(rgb(0x313244)).text_color(rgb(0xcdd6f4)))
                    .child("+")
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.create_conversation(ix, window, cx)
                    })),
            );

        let conversations = project.expanded.then(|| {
            div().flex().flex_col().gap_0p5().children(
                project
                    .conversations
                    .iter()
                    .enumerate()
                    .map(|(cix, conversation)| {
                        let selection = Selection {
                            project: ix,
                            conversation: cix,
                        };
                        let selected = self.selected == Some(selection);
                        let in_worktree = matches!(conversation.workdir, Workdir::Worktree { .. });
                        let menu_prompt = conversation.prompt.clone();
                        div()
                            .id(("conversation", cix))
                            .on_mouse_down(
                                MouseButton::Right,
                                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                    let target = MenuTarget::Conversation(menu_prompt.clone());
                                    this.open_context_menu(target, event.position, cx)
                                }),
                            )
                            .flex()
                            .items_center()
                            .gap_2()
                            .pl(px(28.))
                            .pr_3()
                            .py_1()
                            .rounded_md()
                            .text_sm()
                            .cursor_pointer()
                            .when(selected, |this| {
                                this.bg(rgb(0x313244)).text_color(rgb(0xcdd6f4))
                            })
                            .when(!selected, |this| {
                                this.text_color(rgb(0x9399b2))
                                    .hover(|style| style.bg(rgb(0x1e1e2e)))
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .truncate()
                                    .child(conversation.title.clone()),
                            )
                            .when(
                                !conversation.approvals.is_empty()
                                    || !conversation.questions.is_empty(),
                                |this| {
                                    // Waiting on the user's approval or answer.
                                    this.child(
                                        div()
                                            .flex_none()
                                            .size(px(6.))
                                            .rounded_full()
                                            .bg(rgb(0xf9e2af)),
                                    )
                                },
                            )
                            .when(in_worktree, |this| {
                                this.child(
                                    div()
                                        .flex_none()
                                        .text_xs()
                                        .text_color(rgb(0x6c7086))
                                        .child(WORKTREE_GLYPH),
                                )
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.select(selection, window, cx)
                            }))
                    }),
            )
        });

        div()
            .id(("project", ix))
            .flex()
            .flex_col()
            .gap_0p5()
            .child(header)
            .children(conversations)
            .into_any_element()
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let new_project_button = div()
            .id("new-project")
            .flex()
            .items_center()
            .justify_center()
            .gap_2()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(rgb(0x89b4fa))
            .text_color(rgb(0x1e1e2e))
            .text_sm()
            .font_weight(gpui::FontWeight::SEMIBOLD)
            .cursor_pointer()
            .hover(|style| style.bg(rgb(0xb4befe)))
            .child("+ Open project")
            .on_click(cx.listener(|this, _, window, cx| this.open_project(window, cx)));

        let project_list = div()
            .id("project-list")
            .flex()
            .flex_col()
            .gap_2()
            .flex_1()
            .overflow_y_scroll()
            .children(
                self.projects
                    .iter()
                    .enumerate()
                    .map(|(ix, project)| self.render_project(ix, project, cx)),
            );

        let mut sidebar = div()
            .flex()
            .flex_col()
            .flex_none()
            .w(px(260.))
            .h_full()
            .gap_3()
            .p_3()
            .bg(rgb(0x181825))
            .border_r_1()
            .border_color(rgb(0x313244))
            .child(new_project_button)
            .child(
                div()
                    .px_3()
                    .text_xs()
                    .text_color(rgb(0x6c7086))
                    .child("PROJECTS"),
            )
            .child(project_list);
        // The update footer pins to the bottom of the sidebar, below the
        // project list, and only exists for builds that can update.
        if let Some(footer) = self.render_update_footer(cx) {
            sidebar = sidebar.child(footer);
        }
        // The settings row pins to the very bottom, the way a macOS app
        // keeps its settings entry; cmd-, opens the same window.
        sidebar = sidebar.child(
            div()
                .id("open-settings")
                .px_3()
                .py_1p5()
                .text_xs()
                .text_color(rgb(0x6c7086))
                .cursor_pointer()
                .hover(|style| style.text_color(rgb(0xa6adc8)))
                .child("⚙ Settings")
                .on_click(cx.listener(|this, _, _, cx| this.open_settings(cx))),
        );
        sidebar
    }

    /// The sidebar footer driving the update mechanism: a *check for
    /// updates* control, the outcome of the last check, and an *update*
    /// button once a newer release is known. `None` — no footer at all —
    /// when this build cannot update itself, such as a `cargo run` build
    /// outside any app bundle.
    fn render_update_footer(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.can_update {
            return None;
        }
        let content = match &self.update {
            // Idle and up-to-date both re-run the check: the footer stays a
            // control, not a one-shot report.
            UpdateState::Idle | UpdateState::UpToDate => div()
                .id("check-updates")
                .px_3()
                .py_1p5()
                .text_xs()
                .text_color(rgb(0x6c7086))
                .cursor_pointer()
                .hover(|style| style.text_color(rgb(0xa6adc8)))
                .child(match &self.update {
                    UpdateState::UpToDate => {
                        format!("Up to date · v{}", updater::current_version())
                    }
                    _ => "Check for updates".to_string(),
                })
                .on_click(cx.listener(|this, _, window, cx| this.check_for_updates(window, cx)))
                .into_any_element(),
            UpdateState::Checking => div()
                .px_3()
                .py_1p5()
                .text_xs()
                .text_color(rgb(0x6c7086))
                .child("Checking…")
                .into_any_element(),
            UpdateState::Available { release } => {
                // Owned by the closure below, which must be `'static`.
                let release = release.clone();
                div()
                    .id("install-update")
                    .px_3()
                    .py_1p5()
                    .text_xs()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(rgb(0x89b4fa))
                    .cursor_pointer()
                    .hover(|style| style.text_color(rgb(0xb4befe)))
                    .child(format!("Update to v{} ↓", release.version))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.install_update(release.clone(), window, cx)
                    }))
                    .into_any_element()
            }
            UpdateState::Downloading { release, percent } => {
                let percent = percent.unwrap_or(0);
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .px_3()
                    .py_1p5()
                    .text_xs()
                    .text_color(rgb(0x6c7086))
                    .child(format!("Downloading v{}… {}%", release.version, percent))
                    .child(
                        div()
                            .w_full()
                            .h(px(3.))
                            .rounded_full()
                            .bg(rgb(0x313244))
                            .child(
                                div()
                                    .h_full()
                                    .w(DefiniteLength::Fraction(percent as f32 / 100.0))
                                    .rounded_full()
                                    .bg(rgb(0x89b4fa)),
                            ),
                    )
                    .into_any_element()
            }
            UpdateState::Failed { message, release } => {
                // Owned by the closure below, which must be `'static`.
                let release = release.clone();
                div()
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .px_3()
                    .py_1p5()
                    .text_xs()
                    .child(
                        div()
                            .text_color(rgb(0xf38ba8))
                            .child(format!("Update failed: {message}")),
                    )
                    .child(
                        div()
                            .id("retry-update")
                            .cursor_pointer()
                            .text_color(rgb(0x89b4fa))
                            .hover(|style| style.text_color(rgb(0xb4befe)))
                            .child("Try again")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                // A failed install retries straight into the
                                // download; a failed check checks again.
                                match release.clone() {
                                    Some(release) => this.install_update(release, window, cx),
                                    None => this.check_for_updates(window, cx),
                                }
                            })),
                    )
                    .into_any_element()
            }
        };
        Some(
            div()
                .flex_none()
                .border_t_1()
                .border_color(rgb(0x313244))
                .pt_3()
                .child(content)
                .into_any_element(),
        )
    }

    fn render_message(message: &Message, ctx: &mut TextRenderContext) -> AnyElement {
        match message.role {
            Role::User => div()
                .flex()
                .justify_end()
                .child(
                    div()
                        .max_w(px(CONTENT_MAX_WIDTH * 0.8))
                        .px_4()
                        .py_2p5()
                        .rounded_lg()
                        .bg(rgb(0x313244))
                        .child(ctx.text(message.text.clone(), vec![], vec![], vec![])),
                )
                .into_any_element(),
            Role::Assistant => Self::render_block(message, ctx),
        }
    }

    /// Renders one assistant block — reasoning, reply text or a tool call
    /// — shared by the finished history and the turn still streaming.
    fn render_block(message: &Message, ctx: &mut TextRenderContext) -> AnyElement {
        match message.kind {
            BlockKind::Thinking => Self::render_thinking(&message.text, ctx),
            BlockKind::Tool => Self::render_tool(&message.text),
            BlockKind::Text => Self::render_assistant_text(&message.text, ctx),
        }
    }

    /// Assistant text rendered as markdown: headings, lists, code blocks and
    /// inline styles, shared by finished messages and the turn still
    /// streaming. Parsing is forgiving of half-written syntax, so a streaming
    /// buffer renders as it grows.
    fn render_assistant_text(text: &str, ctx: &mut TextRenderContext) -> AnyElement {
        markdown::render_markdown(text, ctx)
    }

    /// The agent's reasoning that led to a reply: muted and set apart from
    /// the text it preceded, the way a scratch note sits beside an answer.
    fn render_thinking(text: &str, ctx: &mut TextRenderContext) -> AnyElement {
        div()
            .flex()
            .flex_col()
            .gap_1p5()
            .pl_3()
            .border_l_2()
            .border_color(rgb(0x45475a))
            .text_sm()
            .text_color(rgb(0x6c7086))
            .child(
                div()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .child("Thinking"),
            )
            .child(div().italic().child(ctx.text(text, vec![], vec![], vec![])))
            .into_any_element()
    }

    /// A tool call the agent made: a muted block sitting between the
    /// blocks around it, in the order they were produced — the tool's
    /// name, the call it made, and once the call landed what came back.
    fn render_tool(text: &str) -> AnyElement {
        let mut lines = text.lines();
        let name = lines.next().unwrap_or_default();
        div()
            .flex()
            .flex_col()
            .gap_0p5()
            .text_sm()
            .text_color(rgb(0x6c7086))
            .child(format!("🔧 {name}"))
            .children(lines.map(|line| div().child(line.to_string())))
            .into_any_element()
    }

    /// The turn still streaming, rendered below the finished messages:
    /// its blocks in the order the agent produced them, or a working
    /// indicator while none has arrived.
    fn render_streaming(
        conversation: &Conversation,
        ctx: &mut TextRenderContext,
    ) -> Option<AnyElement> {
        let blocks = conversation.blocks.as_ref()?;
        Some(if blocks.is_empty() {
            div()
                .text_sm()
                .text_color(rgb(0x6c7086))
                .child("Working…")
                .into_any_element()
        } else {
            div()
                .flex()
                .flex_col()
                .gap_3()
                .children(
                    blocks
                        .iter()
                        .map(|block| Self::render_stream_block(block, ctx)),
                )
                .into_any_element()
        })
    }

    /// Renders one block of the turn still streaming, by its kind the
    /// way [`Self::render_block`] renders the finished history's.
    fn render_stream_block(block: &StreamBlock, ctx: &mut TextRenderContext) -> AnyElement {
        match block.kind {
            BlockKind::Thinking => Self::render_thinking(&block.text, ctx),
            BlockKind::Tool => Self::render_tool(&block.text),
            BlockKind::Text => Self::render_assistant_text(&block.text, ctx),
        }
    }

    /// Title bar of the main area: what the conversation is, which agent
    /// drives it, and where that agent works.
    fn render_header(
        selection: Selection,
        project: &Project,
        conversation: &Conversation,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        // Badge naming the agent driving a started conversation and the
        // model it really runs: the picked model until the CLI's first
        // response names the concrete one the alias resolved to.
        let agent_badge = conversation.agent.as_ref().map(|_| {
            let picked = conversation.model.label();
            let model = conversation.reported_model.as_ref().unwrap_or(&picked);
            div()
                .flex_none()
                .max_w(px(220.))
                .truncate()
                .px_2()
                .py_0p5()
                .rounded_md()
                .text_xs()
                .text_color(match conversation.agent_kind {
                    AgentKind::Claude => rgb(0x89b4fa),
                    AgentKind::Pi => rgb(0xa6e3a1),
                    AgentKind::Antigravity => rgb(0xfab387),
                })
                .bg(rgb(0x181825))
                .child(format!("{} · {}", conversation.agent_kind.label(), model))
        });
        let badge = match &conversation.workdir {
            Workdir::Project => div()
                .text_color(rgb(0x9399b2))
                .bg(rgb(0x181825))
                .child("Project folder"),
            Workdir::Worktree { branch, .. } => div()
                .text_color(rgb(0xf9e2af))
                .bg(rgb(0x313244))
                .child(format!("{WORKTREE_GLYPH} {branch}")),
        };

        div()
            .flex_none()
            .flex()
            .items_center()
            .gap_4()
            .px_8()
            .py_3()
            .border_b_1()
            .border_color(rgb(0x313244))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .flex_1()
                    .min_w_0()
                    .gap_0p5()
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .text_sm()
                            .child(
                                div()
                                    .flex_none()
                                    .text_color(rgb(0x6c7086))
                                    .child(format!("{} /", project.name)),
                            )
                            .child(
                                div()
                                    .min_w_0()
                                    .truncate()
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child(conversation.title.clone()),
                            ),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(rgb(0x6c7086))
                            .truncate()
                            .child(display_path(conversation.path(&project.path))),
                    ),
            )
            .child(Self::render_permissions_picker(selection, conversation, cx))
            .children(agent_badge)
            .child(
                badge
                    .flex_none()
                    .max_w(px(260.))
                    .truncate()
                    .px_2()
                    .py_0p5()
                    .rounded_md()
                    .text_xs(),
            )
    }

    /// The conversation's permission mode, as a segmented control. Always
    /// available, since a session picks up a change before its next prompt.
    fn render_permissions_picker(
        selection: Selection,
        conversation: &Conversation,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let option = |ix: usize, permissions: Permissions| {
            let active = conversation.permissions == permissions;
            div()
                .id(("permissions", ix))
                .px_2()
                .py_0p5()
                .rounded_md()
                .cursor_pointer()
                .when(active, |this| {
                    this.bg(rgb(0x313244)).text_color(match permissions {
                        Permissions::FullAccess => rgb(0xf38ba8),
                        _ => rgb(0xcdd6f4),
                    })
                })
                .when(!active, |this| {
                    this.text_color(rgb(0x9399b2))
                        .hover(|style| style.text_color(rgb(0xcdd6f4)))
                })
                .child(permissions.label())
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_permissions(selection, permissions, cx)
                }))
        };
        div()
            .flex_none()
            .flex()
            .p_0p5()
            .rounded_lg()
            .text_xs()
            .bg(rgb(0x181825))
            .children(
                Permissions::ALL
                    .into_iter()
                    .enumerate()
                    .map(|(ix, permissions)| option(ix, permissions)),
            )
    }

    /// The oldest tool call waiting on the user, with its verdict buttons,
    /// pinned above the prompt so it stays in view.
    /// The card for the question the agent waits on: each question with
    /// the options the agent offered and a free-text field, plus the send
    /// and skip controls. Enter in the card submits the answer.
    fn render_question(
        selection: Selection,
        conversation: &Conversation,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let request = conversation.questions.first()?;
        let draft = conversation.question_state.as_ref()?;
        let waiting = conversation.questions.len();
        let id = request.id.clone();

        // The send control lights up once every question has an answer.
        let ready = (0..request.questions.len()).all(|index| {
            let typed = draft
                .fields
                .get(index)
                .is_some_and(|field| !field.read(cx).value().trim().is_empty());
            let picked = draft
                .picks
                .get(index)
                .is_some_and(|picks| !picks.is_empty());
            typed || picked
        });

        let submit_id = id.clone();
        let mut card = div()
            .flex()
            .flex_col()
            .gap_2()
            .mb_3()
            .p_3()
            .rounded_lg()
            .border_1()
            .border_color(rgb(0x89b4fa))
            .bg(rgb(0x181825))
            .text_sm()
            .key_context(QUESTION_KEY_CONTEXT)
            .on_action(cx.listener(move |this, _: &SubmitQuestion, _, cx| {
                this.answer_question(selection, &submit_id, cx);
            }));
        card = card.child(
            div()
                .flex()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .child(format!("{} is asking", conversation.agent_kind.label())),
                )
                .when(waiting > 1, |this| {
                    this.child(
                        div()
                            .flex_none()
                            .text_xs()
                            .text_color(rgb(0x6c7086))
                            .child(format!("1 of {waiting}")),
                    )
                }),
        );

        for (index, question) in request.questions.iter().enumerate() {
            let mut row = div().flex().flex_col().gap_1p5();
            row = row.child(
                div()
                    .flex()
                    .items_baseline()
                    .gap_1p5()
                    .when(!question.header.is_empty(), |this| {
                        this.child(
                            div()
                                .flex_none()
                                .text_xs()
                                .text_color(rgb(0x89b4fa))
                                .child(question.header.clone()),
                        )
                    })
                    .child(div().flex_1().min_w_0().child(question.question.clone())),
            );
            if !question.options.is_empty() {
                let mut options = div().flex().flex_wrap().gap_1p5();
                for option in &question.options {
                    let picked = draft
                        .picks
                        .get(index)
                        .is_some_and(|picks| picks.iter().any(|pick| pick == &option.label));
                    let option_id = format!("question-option-{index}-{}", option.label);
                    let mut button = div()
                        .id(option_id)
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(div().child(option.label.clone()));
                    if let Some(description) = &option.description {
                        button = button.child(
                            div()
                                .text_xs()
                                .when(!picked, |this| this.text_color(rgb(0x6c7086)))
                                .child(description.clone()),
                        );
                    }
                    let label = option.label.clone();
                    let request_id = id.clone();
                    button = button
                        .when(picked, |this| {
                            this.bg(rgb(0x89b4fa)).text_color(rgb(0x11111b))
                        })
                        .when(!picked, |this| {
                            this.bg(rgb(0x313244))
                                .hover(|style| style.bg(rgb(0x45475a)))
                        })
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.toggle_question_option(
                                selection,
                                &request_id,
                                index,
                                label.clone(),
                                cx,
                            );
                        }));
                    options = options.child(button);
                }
                row = row.child(options);
            }
            if let Some(field) = draft.fields.get(index) {
                row = row.child(field.clone());
            }
            card = card.child(row);
        }

        let skip_id = id.clone();
        let send_id = id;
        card = card.child(
            div()
                .flex()
                .justify_end()
                .gap_2()
                .child(
                    div()
                        .id("question-skip")
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .bg(rgb(0x313244))
                        .hover(|style| style.bg(rgb(0x45475a)))
                        .child("Skip")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.skip_question(selection, &skip_id, cx);
                        })),
                )
                .child(
                    div()
                        .id("question-answer")
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .cursor_pointer()
                        .when(ready, |this| {
                            this.bg(rgb(0xa6e3a1))
                                .text_color(rgb(0x1e1e2e))
                                .hover(|style| style.bg(rgb(0x94e2d5)))
                        })
                        .when(!ready, |this| {
                            this.bg(rgb(0x313244)).text_color(rgb(0x6c7086))
                        })
                        .child("Answer")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.answer_question(selection, &send_id, cx);
                        })),
                ),
        );
        Some(card.into_any_element())
    }

    fn render_approval(
        selection: Selection,
        conversation: &Conversation,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let request = conversation.approvals.first()?;
        let waiting = conversation.approvals.len();
        let button = |id: &'static str, label: &'static str, allow: bool, primary: bool| {
            let request_id = request.id.clone();
            div()
                .id(id)
                .px_3()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .when(primary, |this| {
                    this.bg(rgb(0xa6e3a1))
                        .text_color(rgb(0x1e1e2e))
                        .hover(|style| style.bg(rgb(0x94e2d5)))
                })
                .when(!primary, |this| {
                    this.bg(rgb(0x313244))
                        .hover(|style| style.bg(rgb(0x45475a)))
                })
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.answer_approval(selection, &request_id, allow, cx)
                }))
        };
        Some(
            div()
                .flex()
                .flex_col()
                .gap_2()
                .mb_3()
                .p_3()
                .rounded_lg()
                .border_1()
                .border_color(rgb(0xf9e2af))
                .bg(rgb(0x181825))
                .text_sm()
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .child(request.title.clone()),
                        )
                        .when(waiting > 1, |this| {
                            this.child(
                                div()
                                    .flex_none()
                                    .text_xs()
                                    .text_color(rgb(0x6c7086))
                                    .child(format!("1 of {waiting}")),
                            )
                        }),
                )
                .when(!request.detail.trim().is_empty(), |this| {
                    this.child(
                        div()
                            .id("approval-detail")
                            .max_h(px(160.))
                            .overflow_y_scroll()
                            .px_2()
                            .py_1p5()
                            .rounded_md()
                            .bg(rgb(0x11111b))
                            .font_family("Menlo")
                            .text_xs()
                            .child(request.detail.clone()),
                    )
                })
                .child(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .text_xs()
                        .child(button("approval-deny", "Deny", false, false))
                        .child(button("approval-allow", "Allow", true, true)),
                )
                .into_any_element(),
        )
    }

    /// Lets a conversation that hasn't started choose between the project
    /// folder and a worktree — checked out for real when the first prompt
    /// arrives — and, while none exists yet, where that worktree branches
    /// off.
    fn render_workdir_picker(
        &self,
        selection: Selection,
        conversation: &Conversation,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let in_worktree = conversation.worktree;
        let source = match &conversation.workdir {
            Workdir::Worktree { source, .. } => source,
            Workdir::Project => &conversation.worktree_source,
        };
        // A worktree that already exists — checked out or stored — has a
        // fixed source; a pending choice is still editable.
        let source_editable = !matches!(conversation.workdir, Workdir::Worktree { .. });

        let option = |cx: &mut Context<Self>,
                      id: &'static str,
                      label: &'static str,
                      active: bool,
                      worktree: bool| {
            div()
                .id(id)
                .px_2p5()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .when(active, |this| {
                    this.bg(rgb(0x313244)).text_color(rgb(0xcdd6f4))
                })
                .when(!active, |this| {
                    this.text_color(rgb(0x9399b2))
                        .hover(|style| style.text_color(rgb(0xcdd6f4)))
                })
                .child(label)
                .on_click(
                    cx.listener(move |this, _, _, cx| this.set_worktree(selection, worktree, cx)),
                )
        };

        div()
            .flex()
            .flex_col()
            .gap_2()
            .text_xs()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_color(rgb(0x6c7086)).child("Work in"))
                    .child(
                        div()
                            .flex()
                            .p_0p5()
                            .rounded_lg()
                            .bg(rgb(0x181825))
                            .border_1()
                            .border_color(rgb(0x313244))
                            .child(option(
                                cx,
                                "workdir-project",
                                "Project folder",
                                !in_worktree,
                                false,
                            ))
                            .child(option(
                                cx,
                                "workdir-worktree",
                                "New worktree",
                                in_worktree,
                                true,
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_color(rgb(0x6c7086)).child("From"))
                    .child(
                        div()
                            .id("worktree-source")
                            .px_2p5()
                            .py_1()
                            .rounded_md()
                            .when(source_editable, |this| {
                                this.cursor_pointer()
                                    .bg(rgb(0x181825))
                                    .border_1()
                                    .border_color(rgb(0x313244))
                                    .text_color(rgb(0xcdd6f4))
                                    .hover(|style| style.text_color(rgb(0x89b4fa)))
                            })
                            .when(!source_editable, |this| this.text_color(rgb(0x9399b2)))
                            .child(match source_editable {
                                true => format!("{} ▾", source.label()),
                                false => source.label().to_string(),
                            })
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.toggle_worktree_menu(selection, window, cx)
                            })),
                    ),
            )
            .children(self.render_worktree_menu(selection, source, cx))
    }

    /// The source dropdown under the picker: the two fixed sources, then
    /// the project's branches once fetched.
    fn render_worktree_menu(
        &self,
        selection: Selection,
        source: &WorktreeSource,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let branches = match &self.worktree_menu {
            WorktreeMenu::Closed => return None,
            WorktreeMenu::Loading(_) => vec![
                div()
                    .px_2p5()
                    .py_1()
                    .text_color(rgb(0x6c7086))
                    .child("Loading branches…")
                    .into_any_element(),
            ],
            WorktreeMenu::Failed(err) => vec![
                div()
                    .px_2p5()
                    .py_1()
                    .text_color(rgb(0xf38ba8))
                    .child(format!("Could not list branches: {err}"))
                    .into_any_element(),
            ],
            WorktreeMenu::Open(branches) => {
                if branches.is_empty() {
                    vec![
                        div()
                            .px_2p5()
                            .py_1()
                            .text_color(rgb(0x6c7086))
                            .child("No branches")
                            .into_any_element(),
                    ]
                } else {
                    branches
                        .iter()
                        .map(|name| {
                            let name = name.clone();
                            let selected =
                                matches!(source, WorktreeSource::Branch(chosen) if *chosen == name);
                            div()
                                .id(name.clone())
                                .px_2p5()
                                .py_1()
                                .rounded_md()
                                .cursor_pointer()
                                .when(selected, |this| {
                                    this.bg(rgb(0x313244)).text_color(rgb(0xcdd6f4))
                                })
                                .when(!selected, |this| {
                                    this.text_color(rgb(0x9399b2)).hover(|style| {
                                        style.bg(rgb(0x313244)).text_color(rgb(0xcdd6f4))
                                    })
                                })
                                .child(name.clone())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.set_worktree_source(
                                        selection,
                                        WorktreeSource::Branch(name.clone()),
                                        cx,
                                    )
                                }))
                                .into_any_element()
                        })
                        .collect()
                }
            }
        };

        let choice = |cx: &mut Context<Self>,
                      id: &'static str,
                      label: &'static str,
                      chosen: WorktreeSource| {
            let active = *source == chosen;
            div()
                .id(id)
                .px_2p5()
                .py_1()
                .rounded_md()
                .cursor_pointer()
                .when(active, |this| {
                    this.bg(rgb(0x313244)).text_color(rgb(0xcdd6f4))
                })
                .when(!active, |this| {
                    this.text_color(rgb(0x9399b2))
                        .hover(|style| style.text_color(rgb(0xcdd6f4)))
                })
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.set_worktree_source(selection, chosen.clone(), cx)
                }))
                .into_any_element()
        };

        Some(
            div()
                .id("worktree-menu")
                .flex()
                .flex_col()
                .gap_0p5()
                .p_1()
                .rounded_lg()
                .bg(rgb(0x181825))
                .border_1()
                .border_color(rgb(0x313244))
                .max_h(px(220.))
                .overflow_y_scroll()
                .child(choice(
                    cx,
                    "worktree-source-origin",
                    "origin (default branch)",
                    WorktreeSource::Origin,
                ))
                .child(choice(
                    cx,
                    "worktree-source-checkout",
                    "current checkout",
                    WorktreeSource::Checkout,
                ))
                .children(branches)
                .into_any_element(),
        )
    }

    /// The Claude models offered in the picker, floating aliases first.
    pub(crate) fn claude_model_choices() -> [ClaudeModel; 8] {
        [
            ClaudeModel::Sonnet,
            ClaudeModel::Opus,
            ClaudeModel::Haiku,
            ClaudeModel::Fable,
            ClaudeModel::Best,
            ClaudeModel::OpusPlan,
            ClaudeModel::Sonnet1m,
            ClaudeModel::Opus1m,
        ]
    }

    fn render_conversation(
        conversation: &Conversation,
        ctx: &mut TextRenderContext,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        div()
            .relative()
            .flex()
            .flex_col()
            .flex_1()
            .min_h_0()
            .child(
                div()
                    .id("conversation")
                    .track_scroll(&conversation.scroll_handle)
                    .overflow_y_scroll()
                    .flex_1()
                    .min_h_0()
                    .px_8()
                    .pt_8()
                    .pb_4()
                    // A press that reaches the conversation itself — a text
                    // block stops propagation of its own — dismisses the
                    // selection, and a right-click over a selection offers
                    // to copy it.
                    .on_any_mouse_down(cx.listener(|this, event: &MouseDownEvent, _, cx| {
                        match event.button {
                            MouseButton::Left => {
                                if this.text_store.clear() {
                                    cx.notify();
                                }
                            }
                            MouseButton::Right if this.text_store.has_selection() => {
                                this.open_context_menu(MenuTarget::Text, event.position, cx);
                            }
                            _ => {}
                        }
                    }))
                    .child(
                        div()
                            .mx_auto()
                            .w_full()
                            .max_w(px(CONTENT_MAX_WIDTH))
                            .flex()
                            .flex_col()
                            .gap_6()
                            .text_size(px(15.))
                            .line_height(px(22.))
                            // Collected in order: the streaming turn's
                            // blocks claim their ordinals after the
                            // finished messages', matching where they
                            // render.
                            .children(
                                conversation
                                    .messages
                                    .iter()
                                    .map(|message| Self::render_message(message, ctx))
                                    .collect::<Vec<_>>()
                                    .into_iter()
                                    .chain(Self::render_streaming(conversation, ctx)),
                            ),
                    ),
            )
            .child(
                div()
                    .absolute()
                    .top_0()
                    .right_0()
                    .h_full()
                    .w(px(SCROLLBAR_WIDTH))
                    .child(Scrollbar::vertical(
                        &conversation.scroll_handle,
                        &conversation.scrollbar,
                    )),
            )
    }
}

impl Render for Workspace {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        // The conversation's selectable blocks claim their document-order
        // ordinals and register their text as the render walks it; the
        // registry is what a selection resolves against when copying.
        let mut text_ctx = TextRenderContext::new(self.text_store.clone());
        let main = div().flex().flex_col().flex_1().min_w_0().h_full();
        let main = match self.selected.and_then(|selection| {
            let project = self.projects.get(selection.project)?;
            let conversation = project.conversations.get(selection.conversation)?;
            Some((selection, project, conversation))
        }) {
            None => main,
            Some((selection, project, conversation)) => {
                let main = main.child(Self::render_header(selection, project, conversation, cx));
                let prompt = conversation.prompt.clone();
                if conversation.messages.is_empty() {
                    // New conversation: the prompt is centered, with the
                    // workdir choice below it; the model picker opens from
                    // the prompt's selector chip.
                    main.child(
                        div()
                            .flex()
                            .flex_1()
                            .min_h_0()
                            .items_center()
                            .justify_center()
                            .p_8()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_3()
                                    .w_full()
                                    .max_w(px(CONTENT_MAX_WIDTH))
                                    .child(self.render_prompt_with_mentions(prompt, cx))
                                    .child(self.render_workdir_picker(selection, conversation, cx)),
                            ),
                    )
                } else {
                    // With history: the conversation scrolls, the prompt stays pinned below.
                    let question = Self::render_question(selection, conversation, cx);
                    let approval = Self::render_approval(selection, conversation, cx);
                    main.child(Self::render_conversation(conversation, &mut text_ctx, cx))
                        .child(
                            div().flex_none().px_8().pb_8().pt_2().child(
                                div()
                                    .mx_auto()
                                    .w_full()
                                    .max_w(px(CONTENT_MAX_WIDTH))
                                    .children(question)
                                    .children(approval)
                                    .child(self.render_prompt_with_mentions(prompt, cx)),
                            ),
                        )
                }
            }
        };
        self.text_registry = text_ctx.registry;

        let mut root = div()
            .flex()
            .size_full()
            .bg(rgb(0x1e1e2e))
            .text_color(rgb(0xcdd6f4))
            .child(self.render_sidebar(cx))
            .child(main);
        // The picker modal overlays the whole window, above everything.
        if self.modal_open
            && self
                .selected_conversation()
                .is_some_and(|conversation| conversation.messages.is_empty())
        {
            let data = self.modal_data(self.selected_conversation().unwrap(), cx);
            root = root.child(model_modal(&self.search, &data, cx));
        }
        if let Some(menu) = self.render_context_menu(cx) {
            root = root.child(menu);
        }
        root
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktree_branches_are_prefixed_over_a_random_suffix() {
        let branch = worktree_branch("my-agent");
        let (prefix, suffix) = branch.split_once('/').unwrap();
        assert_eq!(prefix, "my-agent");
        assert_eq!(suffix.len(), 16);
        assert!(suffix.chars().all(|c| c.is_ascii_alphanumeric()));

        // Two branches never repeat the same suffix.
        assert_ne!(worktree_branch("my-agent"), branch);
    }

    #[test]
    fn prefixes_are_normalized_to_valid_git_branch_names() {
        // Characters git forbids in a ref name become dashes…
        assert!(worktree_branch("my agent").starts_with("my-agent/"));
        assert!(worktree_branch("a:b").starts_with("a-b/"));
        // …consecutive dots and slashes collapse, and a component git
        // rejects on its own — one beginning with a dot or ending in
        // `.lock` — loses the offending part.
        assert!(worktree_branch("a..b").starts_with("a.b/"));
        assert!(worktree_branch(".foo/").starts_with("foo/"));
        assert!(worktree_branch("foo/.hidden").starts_with("foo/hidden/"));
        assert!(worktree_branch("foo.lock").starts_with("foo/"));
        // …and a branch name git is asked for from the CLI cannot begin
        // with a dash: its option parser reads one as a switch — even
        // when an empty component came before it, as in `/-foo`.
        assert!(worktree_branch("-foo").starts_with("foo/"));
        assert!(worktree_branch("/-foo").starts_with("foo/"));
        assert!(worktree_branch("/-/foo").starts_with("foo/"));
        assert!(worktree_branch("-").starts_with(&format!("{DEFAULT_BRANCH_PREFIX}/")));

        // …and a component over the filesystem's 255-byte name limit is
        // cut back to it, on a character boundary.
        let long = worktree_branch(&"a".repeat(300));
        let (component, _) = long.split_once('/').unwrap();
        assert_eq!(component.len(), 255);
        let long = worktree_branch(&"🎉".repeat(100));
        let (component, _) = long.split_once('/').unwrap();
        assert!(component.len() <= 255 && component.is_char_boundary(component.len()));

        // …and a prefix of many components keeps only what fits the
        // total budget, never cutting a component in half.
        let long = worktree_branch(&"ab/".repeat(200));
        let (prefix, suffix) = long.rsplit_once('/').unwrap();
        assert_eq!(suffix.len(), BRANCH_SUFFIX_LEN);
        assert!(prefix.len() <= MAX_PREFIX_BYTES);
        assert!(prefix.split('/').all(|component| component == "ab"));
        // A prefix left with nothing usable falls back to the default
        // rather than naming a branch `/…`.
        assert!(worktree_branch("   ").starts_with(&format!("{DEFAULT_BRANCH_PREFIX}/")));
        assert!(worktree_branch("...").starts_with(&format!("{DEFAULT_BRANCH_PREFIX}/")));
    }
}
